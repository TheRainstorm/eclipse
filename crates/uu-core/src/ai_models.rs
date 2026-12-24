//! Centralized AI model & ONNX Runtime asset management strictly under `<app_dir>/ai/`.
//!
//! Layout (all kept inside the Eclipse software directory, preserved across updates):
//! ```text
//! <app_dir>/ai/
//!   runtimes/
//!     directml/onnxruntime.dll      (Windows DirectML — Intel / AMD / NVIDIA)
//!     linux-x64/libonnxruntime.so   (Linux x64)
//!   models/
//!     sr/                           (Super Resolution .onnx models)
//!     vfi/                          (Frame Interpolation .onnx models)
//!     hdr/                          (Auto HDR .onnx models)
//!   engine-cache/                   (TensorRT / OpenVINO compiled engine cache)
//! ```
use anyhow::{anyhow, ensure, Context, Result};
use flate2::read::{DeflateDecoder, GzDecoder};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

pub const GITHUB_MIRROR_PREFIXES: &[&str] = &[
    "https://ghfast.top/",
    "https://gh-proxy.com/",
    "https://ghproxy.net/",
];

pub const HF_MIRROR_HOST: &str = "https://hf-mirror.com";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetKind {
    Runtime,
    SuperResolution,
    FrameInterpolation,
    AutoHdr,
}

impl AssetKind {
    pub fn subdir(self) -> &'static str {
        match self {
            Self::Runtime => "runtimes",
            Self::SuperResolution => "models/sr",
            Self::FrameInterpolation => "models/vfi",
            Self::AutoHdr => "models/hdr",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GpuTier {
    /// Works smoothly even on Intel 11th+ UHD / Iris Xe iGPUs.
    Igpu,
    /// Recommended for Intel Arc B390 / mid-range discrete GPUs.
    MidGpu,
    /// Designed for flagship discrete GPUs (RTX 4090 / RX 7900 XTX).
    FlagshipGpu,
}

impl GpuTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Igpu => uu_i18n::text("核显可用"),
            Self::MidGpu => uu_i18n::text("Arc / 主流独显"),
            Self::FlagshipGpu => uu_i18n::text("旗舰独显 (4090 / 7900XTX)"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    Raw,
    Zip,
    TarGz,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformScope {
    All,
    Windows,
    Linux,
}

impl PlatformScope {
    pub fn matches_current(self) -> bool {
        match self {
            Self::All => true,
            Self::Windows => cfg!(windows),
            Self::Linux => cfg!(target_os = "linux"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BuiltinAsset {
    pub id: &'static str,
    pub kind: AssetKind,
    pub platform: PlatformScope,
    pub display_name: &'static str,
    pub license: &'static str,
    /// Relative path under `<ai_root>/<kind.subdir()>/`.
    pub rel_path: &'static str,
    pub size_hint_bytes: u64,
    pub tier: GpuTier,
    /// True if this model can execute natively inside D3D11 HLSL shaders
    /// without needing `onnxruntime.dll`.
    pub native_shader_capable: bool,
    pub url: &'static str,
    pub archive: ArchiveFormat,
    /// Entry suffix inside `.nupkg`/`.zip`/`.tgz` to extract (when `archive != Raw`).
    pub extract_entry: Option<&'static str>,
}

impl BuiltinAsset {
    pub fn dest_path(&self, root: &Path) -> PathBuf {
        root.join(self.kind.subdir()).join(self.rel_path)
    }

    pub fn file_name(&self) -> &str {
        Path::new(self.rel_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(self.rel_path)
    }

    pub fn is_installed(&self, root: &Path) -> bool {
        fs::metadata(self.dest_path(root))
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    }

    pub fn installed_bytes(&self, root: &Path) -> Option<u64> {
        let meta = fs::metadata(self.dest_path(root)).ok()?;
        (meta.is_file() && meta.len() > 0).then_some(meta.len())
    }
}

pub const BUILTIN_ASSETS: &[BuiltinAsset] = &[
    BuiltinAsset {
        id: "ort-directml-win-x64",
        kind: AssetKind::Runtime,
        platform: PlatformScope::Windows,
        display_name: "ONNX Runtime DirectML 1.20.1 (Windows x64)",
        license: "MIT",
        rel_path: "directml/onnxruntime.dll",
        size_hint_bytes: 15_800_000,
        tier: GpuTier::Igpu,
        native_shader_capable: false,
        url: "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.20.1/microsoft.ml.onnxruntime.directml.1.20.1.nupkg",
        archive: ArchiveFormat::Zip,
        extract_entry: Some("runtimes/win-x64/native/onnxruntime.dll"),
    },
    BuiltinAsset {
        id: "ort-linux-x64",
        kind: AssetKind::Runtime,
        platform: PlatformScope::Linux,
        display_name: "ONNX Runtime 1.20.1 (Linux x64)",
        license: "MIT",
        rel_path: "linux-x64/libonnxruntime.so",
        size_hint_bytes: 12_500_000,
        tier: GpuTier::Igpu,
        native_shader_capable: false,
        url: "https://github.com/microsoft/onnxruntime/releases/download/v1.20.1/onnxruntime-linux-x64-1.20.1.tgz",
        archive: ArchiveFormat::TarGz,
        extract_entry: Some("lib/libonnxruntime.so.1.20.1"),
    },
    BuiltinAsset {
        id: "artcnn-c4f16-dn",
        kind: AssetKind::SuperResolution,
        platform: PlatformScope::All,
        display_name: "ArtCNN C4F16 DN (2× 实时神经超分·免引擎直跑)",
        license: "MIT",
        rel_path: "ArtCNN_C4F16_DN.onnx",
        size_hint_bytes: 52_000,
        tier: GpuTier::Igpu,
        native_shader_capable: true,
        url: "https://github.com/Artoriuz/ArtCNN/releases/download/v1.6.2/ArtCNN_C4F16_DN.onnx",
        archive: ArchiveFormat::Raw,
        extract_entry: None,
    },
    BuiltinAsset {
        id: "artcnn-c4f32-dn",
        kind: AssetKind::SuperResolution,
        platform: PlatformScope::All,
        display_name: "ArtCNN C4F32 DN (2× 精细纹理超分)",
        license: "MIT",
        rel_path: "ArtCNN_C4F32_DN.onnx",
        size_hint_bytes: 198_000,
        tier: GpuTier::Igpu,
        native_shader_capable: false,
        url: "https://github.com/Artoriuz/ArtCNN/releases/download/v1.6.2/ArtCNN_C4F32_DN.onnx",
        archive: ArchiveFormat::Raw,
        extract_entry: None,
    },
    BuiltinAsset {
        id: "artcnn-r8f64",
        kind: AssetKind::SuperResolution,
        platform: PlatformScope::All,
        display_name: "ArtCNN R8F64 (2× 高画质深度残差超分)",
        license: "MIT",
        rel_path: "ArtCNN_R8F64.onnx",
        size_hint_bytes: 3_750_000,
        tier: GpuTier::MidGpu,
        native_shader_capable: false,
        url: "https://github.com/Artoriuz/ArtCNN/releases/download/v1.6.2/ArtCNN_R8F64.onnx",
        archive: ArchiveFormat::Raw,
        extract_entry: None,
    },
    BuiltinAsset {
        id: "realesr-animevideov3",
        kind: AssetKind::SuperResolution,
        platform: PlatformScope::All,
        display_name: "Real-ESRGAN AnimeVideo v3 (4× 动漫/游戏画面)",
        license: "BSD-3",
        rel_path: "animevideov3_nchw_512x512_fp32.onnx",
        size_hint_bytes: 2_550_000,
        tier: GpuTier::MidGpu,
        native_shader_capable: false,
        url: "https://huggingface.co/Tomoali/realesr-animevideov3-onnx/resolve/main/animevideov3_nchw_512x512_fp32.onnx",
        archive: ArchiveFormat::Raw,
        extract_entry: None,
    },
    BuiltinAsset {
        id: "realplksr-x2",
        kind: AssetKind::SuperResolution,
        platform: PlatformScope::All,
        display_name: "RealPLKSR 2× (旗舰写实细节重建超分)",
        license: "Apache-2.0",
        rel_path: "realplksr_x2.onnx",
        size_hint_bytes: 31_000_000,
        tier: GpuTier::FlagshipGpu,
        native_shader_capable: false,
        url: "https://huggingface.co/gumka/realplksr-onnx/resolve/main/model_x2.onnx",
        archive: ArchiveFormat::Raw,
        extract_entry: None,
    },
    BuiltinAsset {
        id: "rife-v425-lite",
        kind: AssetKind::FrameInterpolation,
        platform: PlatformScope::All,
        display_name: "RIFE v4.25-lite (AI 神经网络实时补帧)",
        license: "MIT",
        rel_path: "rife_v425lite.onnx",
        size_hint_bytes: 23_800_000,
        tier: GpuTier::MidGpu,
        native_shader_capable: false,
        url: "https://huggingface.co/t9749/rife-4.25-lite-onnx/resolve/main/rife_v425lite.onnx",
        archive: ArchiveFormat::Raw,
        extract_entry: None,
    },
];

/// Returns the centralized AI directory strictly inside the Eclipse executable folder: `<app_dir>/ai/`.
pub fn ai_root() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("ai");
        }
    }
    PathBuf::from("ai")
}

pub fn runtimes_dir(root: &Path) -> PathBuf {
    root.join("runtimes")
}

pub fn sr_models_dir(root: &Path) -> PathBuf {
    root.join("models").join("sr")
}

pub fn vfi_models_dir(root: &Path) -> PathBuf {
    root.join("models").join("vfi")
}

pub fn hdr_models_dir(root: &Path) -> PathBuf {
    root.join("models").join("hdr")
}

pub fn engine_cache_dir(root: &Path) -> PathBuf {
    root.join("engine-cache")
}

pub fn ensure_layout(root: &Path) -> Result<()> {
    for dir in [
        runtimes_dir(root),
        sr_models_dir(root),
        vfi_models_dir(root),
        hdr_models_dir(root),
        engine_cache_dir(root),
    ] {
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create AI directory {}", dir.display()))?;
    }
    Ok(())
}

/// Download mirror preference for AI model & runtime fetching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MirrorPreference {
    /// Try domestic mirrors first for GitHub / HuggingFace, then direct fallback.
    #[default]
    MirrorFirst,
    /// Try direct URL first, then domestic mirrors on failure.
    DirectFirst,
    /// Direct URL only.
    DirectOnly,
}

/// Expands a canonical upstream URL into ordered download candidate URLs with
/// domestic mirror support for GitHub (`ghfast.top` / `gh-proxy.com` / `ghproxy.net`)
/// and HuggingFace (`hf-mirror.com`), while keeping NuGet direct.
pub fn candidate_urls(
    canonical_url: &str,
    pref: MirrorPreference,
    custom_github_prefix: Option<&str>,
) -> Vec<String> {
    let mut mirrors = Vec::new();
    if canonical_url.starts_with("https://github.com/") {
        if let Some(custom) = custom_github_prefix
            .map(str::trim)
            .filter(|s| s.starts_with("https://"))
        {
            let prefix = if custom.ends_with('/') {
                custom.to_owned()
            } else {
                format!("{custom}/")
            };
            mirrors.push(format!("{prefix}{canonical_url}"));
        }
        for prefix in GITHUB_MIRROR_PREFIXES {
            let candidate = format!("{prefix}{canonical_url}");
            if !mirrors.contains(&candidate) {
                mirrors.push(candidate);
            }
        }
    } else if let Some(rest) = canonical_url.strip_prefix("https://huggingface.co/") {
        mirrors.push(format!("{HF_MIRROR_HOST}/{rest}"));
    }

    let mut urls = Vec::new();
    match pref {
        MirrorPreference::MirrorFirst => {
            urls.extend(mirrors);
            urls.push(canonical_url.to_owned());
        }
        MirrorPreference::DirectFirst => {
            urls.push(canonical_url.to_owned());
            urls.extend(mirrors);
        }
        MirrorPreference::DirectOnly => {
            urls.push(canonical_url.to_owned());
        }
    }
    urls
}

/// Checks if a single filename component is safe (no directory traversal).
pub fn is_safe_model_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Resolves the active ONNX Runtime shared library under `<ai_root>/runtimes/`.
pub fn resolve_runtime_library(root: &Path) -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            "directml/onnxruntime.dll",
            "tensorrt/onnxruntime.dll",
            "openvino/onnxruntime.dll",
            "onnxruntime.dll",
        ]
    } else {
        &["linux-x64/libonnxruntime.so", "libonnxruntime.so"]
    };
    let base = runtimes_dir(root);
    for rel in candidates {
        let p = base.join(rel);
        if fs::metadata(&p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
            return Some(p);
        }
    }
    None
}

/// Resolves `ArtCNN_C4F16_DN.onnx` for zero-dependency native D3D11 HLSL execution.
pub fn resolve_artcnn_c4f16_path(root: &Path) -> Option<PathBuf> {
    let p = sr_models_dir(root).join("ArtCNN_C4F16_DN.onnx");
    fs::metadata(&p)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
        .then_some(p)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledModel {
    pub file_name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub builtin_id: Option<&'static str>,
    pub display_name: String,
}

/// Lists all `.onnx` models installed under `<ai_root>/models/{sr,vfi,hdr}/`.
pub fn list_installed_models(root: &Path, kind: AssetKind) -> Vec<InstalledModel> {
    let dir = root.join(kind.subdir());
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext_ok = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("onnx"))
            .unwrap_or(false);
        if !ext_ok {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if size_bytes == 0 {
            continue;
        }
        let builtin = BUILTIN_ASSETS
            .iter()
            .find(|a| a.kind == kind && a.file_name().eq_ignore_ascii_case(&file_name));
        items.push(InstalledModel {
            display_name: builtin
                .map(|b| b.display_name.to_owned())
                .unwrap_or_else(|| file_name.clone()),
            builtin_id: builtin.map(|b| b.id),
            file_name,
            path,
            size_bytes,
        });
    }
    items.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    items
}

/// Resolves the best SR `.onnx` model path under `<ai_root>/models/sr/`.
pub fn resolve_sr_model_path(root: &Path, preferred_file: &str) -> Option<PathBuf> {
    let dir = sr_models_dir(root);
    let preferred = preferred_file.trim();
    if !preferred.is_empty() && is_safe_model_filename(preferred) {
        let exact = dir.join(preferred);
        if fs::metadata(&exact).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
            return Some(exact);
        }
    }
    const PRIORITY: &[&str] = &[
        "ArtCNN_C4F16_DN.onnx",
        "ArtCNN_C4F32_DN.onnx",
        "ArtCNN_R8F64.onnx",
        "animevideov3_nchw_512x512_fp32.onnx",
        "realplksr_x2.onnx",
    ];
    for name in PRIORITY {
        let p = dir.join(name);
        if fs::metadata(&p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
            return Some(p);
        }
    }
    list_installed_models(root, AssetKind::SuperResolution)
        .into_iter()
        .next()
        .map(|m| m.path)
}

/// Resolves the best VFI `.onnx` model path under `<ai_root>/models/vfi/`.
pub fn resolve_vfi_model_path(root: &Path, preferred_file: &str) -> Option<PathBuf> {
    let dir = vfi_models_dir(root);
    let preferred = preferred_file.trim();
    if !preferred.is_empty() && is_safe_model_filename(preferred) {
        let exact = dir.join(preferred);
        if fs::metadata(&exact).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
            return Some(exact);
        }
    }
    let rife = dir.join("rife_v425lite.onnx");
    if fs::metadata(&rife).map(|m| m.is_file() && m.len() > 0).unwrap_or(false) {
        return Some(rife);
    }
    list_installed_models(root, AssetKind::FrameInterpolation)
        .into_iter()
        .next()
        .map(|m| m.path)
}

/// Installs a downloaded payload (raw `.onnx`, `.nupkg`/`.zip`, or `.tgz`) atomically
/// into `asset.dest_path(root)`.
pub fn install_downloaded_payload(root: &Path, asset: &BuiltinAsset, temp_payload: &Path) -> Result<PathBuf> {
    let dest = asset.dest_path(root);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    match asset.archive {
        ArchiveFormat::Raw => {
            let meta = fs::metadata(temp_payload)?;
            ensure!(meta.len() > 0, "downloaded model file is empty");
            atomic_replace(temp_payload, &dest)?;
        }
        ArchiveFormat::Zip => {
            let entry = asset
                .extract_entry
                .ok_or_else(|| anyhow!("missing zip entry specification"))?;
            extract_zip_entry(temp_payload, entry, &dest)?;
        }
        ArchiveFormat::TarGz => {
            let entry = asset
                .extract_entry
                .ok_or_else(|| anyhow!("missing tar.gz entry specification"))?;
            extract_tgz_entry(temp_payload, entry, &dest)?;
        }
    }
    Ok(dest)
}

/// Imports a user-supplied local `.onnx` model or runtime archive/library into `<ai_root>/`.
pub fn import_local_file(root: &Path, kind: AssetKind, source: &Path) -> Result<PathBuf> {
    ensure!(source.is_file(), "source file does not exist");
    let ext = source
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match kind {
        AssetKind::Runtime => {
            let dest = if cfg!(windows) {
                runtimes_dir(root).join("directml").join("onnxruntime.dll")
            } else {
                runtimes_dir(root).join("linux-x64").join("libonnxruntime.so")
            };
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            if ext == "nupkg" || ext == "zip" {
                let needle = if cfg!(windows) {
                    "onnxruntime.dll"
                } else {
                    "libonnxruntime.so"
                };
                extract_zip_entry(source, needle, &dest)?;
            } else if ext == "tgz" || ext == "gz" {
                extract_tgz_entry(source, "libonnxruntime.so", &dest)?;
            } else if ext == "dll" || ext == "so" {
                copy_atomic(source, &dest)?;
            } else {
                return Err(anyhow!("unsupported runtime file extension: .{ext}"));
            }
            Ok(dest)
        }
        AssetKind::SuperResolution | AssetKind::FrameInterpolation | AssetKind::AutoHdr => {
            ensure!(ext == "onnx", "model file must have .onnx extension");
            let file_name = source
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow!("invalid source filename"))?;
            ensure!(is_safe_model_filename(file_name), "unsafe model filename");
            let dir = root.join(kind.subdir());
            fs::create_dir_all(&dir)?;
            let dest = dir.join(file_name);
            copy_atomic(source, &dest)?;
            Ok(dest)
        }
    }
}

/// Removes an installed file only if it resides strictly inside `root`.
pub fn delete_asset_file(root: &Path, target: &Path) -> Result<()> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    ensure!(
        canon_target.starts_with(&canon_root),
        "refusing to delete path outside ai directory"
    );
    if target.exists() {
        fs::remove_file(target)?;
    }
    Ok(())
}

/// Extracts a single file whose internal ZIP path ends with `entry_suffix` (case-insensitive)
/// supporting both Stored (method 0) and Deflate (method 8) entries without external zip crates.
pub fn extract_zip_entry(zip_path: &Path, entry_suffix: &str, dest_path: &Path) -> Result<()> {
    let mut file = File::open(zip_path)
        .with_context(|| format!("failed to open archive {}", zip_path.display()))?;
    let file_len = file.metadata()?.len();
    ensure!(file_len >= 22, "archive too small to be a valid ZIP");

    // Locate End-of-Central-Directory (EOCD) signature 0x06054b50 within last 66 KiB.
    let tail_len = file_len.min(65535 + 22) as usize;
    file.seek(SeekFrom::Start(file_len - tail_len as u64))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let eocd_pos = tail
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| anyhow!("ZIP end-of-central-directory signature not found"))?;
    ensure!(eocd_pos + 22 <= tail.len(), "truncated ZIP EOCD");
    let cd_entries = u16::from_le_bytes([tail[eocd_pos + 10], tail[eocd_pos + 11]]) as usize;
    let cd_size = u32::from_le_bytes([
        tail[eocd_pos + 12],
        tail[eocd_pos + 13],
        tail[eocd_pos + 14],
        tail[eocd_pos + 15],
    ]) as usize;
    let cd_offset = u32::from_le_bytes([
        tail[eocd_pos + 16],
        tail[eocd_pos + 17],
        tail[eocd_pos + 18],
        tail[eocd_pos + 19],
    ]) as u64;

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd)?;

    let suffix_lower = entry_suffix.replace('\\', "/").to_ascii_lowercase();
    let mut pos = 0usize;
    let mut found: Option<(u16, u64, u64)> = None; // (method, comp_size, local_header_off)

    for _ in 0..cd_entries {
        if pos + 46 > cd.len() {
            break;
        }
        ensure!(
            &cd[pos..pos + 4] == b"PK\x01\x02",
            "corrupt ZIP central directory header"
        );
        let method = u16::from_le_bytes([cd[pos + 10], cd[pos + 11]]);
        let comp_size =
            u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let local_off =
            u32::from_le_bytes([cd[pos + 42], cd[pos + 43], cd[pos + 44], cd[pos + 45]]) as u64;
        ensure!(pos + 46 + name_len <= cd.len(), "truncated ZIP entry name");
        let name = String::from_utf8_lossy(&cd[pos + 46..pos + 46 + name_len])
            .replace('\\', "/")
            .to_ascii_lowercase();
        if name.ends_with(&suffix_lower) {
            found = Some((method, comp_size, local_off));
            break;
        }
        pos += 46 + name_len + extra_len + comment_len;
    }

    let (method, comp_size, local_off) =
        found.ok_or_else(|| anyhow!("entry `{entry_suffix}` not found in ZIP archive"))?;

    file.seek(SeekFrom::Start(local_off))?;
    let mut lfh = [0u8; 30];
    file.read_exact(&mut lfh)?;
    ensure!(&lfh[0..4] == b"PK\x03\x04", "corrupt ZIP local file header");
    let lfh_name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as u64;
    let lfh_extra_len = u16::from_le_bytes([lfh[28], lfh[29]]) as u64;
    file.seek(SeekFrom::Start(local_off + 30 + lfh_name_len + lfh_extra_len))?;

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let part_path = temp_part_path(dest_path);
    let mut out = File::create(&part_path)?;
    let mut limited = file.take(comp_size);
    match method {
        0 => {
            std::io::copy(&mut limited, &mut out)?;
        }
        8 => {
            let mut dec = DeflateDecoder::new(limited);
            std::io::copy(&mut dec, &mut out)?;
        }
        other => {
            let _ = fs::remove_file(&part_path);
            return Err(anyhow!("unsupported ZIP compression method {other}"));
        }
    }
    out.flush()?;
    drop(out);
    atomic_replace(&part_path, dest_path)
}

/// Extracts a single regular file whose tar path ends with `entry_suffix` from a `.tar.gz`/`.tgz`.
pub fn extract_tgz_entry(tgz_path: &Path, entry_suffix: &str, dest_path: &Path) -> Result<()> {
    let file = File::open(tgz_path)?;
    let mut gz = GzDecoder::new(file);
    let suffix_lower = entry_suffix.replace('\\', "/").to_ascii_lowercase();
    let mut header = [0u8; 512];
    loop {
        match gz.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = header[0..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&header[0..name_end]).into_owned();
        let prefix_end = header[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        let prefix = String::from_utf8_lossy(&header[345..345 + prefix_end]);
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let size_str = String::from_utf8_lossy(&header[124..136])
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
            .to_owned();
        let size = u64::from_str_radix(&size_str, 8).unwrap_or(0);
        let typeflag = header[156];
        let is_regular = typeflag == 0 || typeflag == b'0';
        let padded = ((size + 511) / 512) * 512;

        if is_regular && full_name.to_ascii_lowercase().ends_with(&suffix_lower) {
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let part_path = temp_part_path(dest_path);
            let mut out = File::create(&part_path)?;
            std::io::copy(&mut Read::by_ref(&mut gz).take(size), &mut out)?;
            out.flush()?;
            drop(out);
            return atomic_replace(&part_path, dest_path);
        }
        // Skip payload + padding.
        if padded > 0 {
            std::io::copy(&mut Read::by_ref(&mut gz).take(padded), &mut std::io::sink())?;
        }
    }
    Err(anyhow!("entry `{entry_suffix}` not found in tar.gz archive"))
}

fn temp_part_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn copy_atomic(src: &Path, dest: &Path) -> Result<()> {
    let part = temp_part_path(dest);
    fs::copy(src, &part)?;
    atomic_replace(&part, dest)
}

fn atomic_replace(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    if let Err(err) = fs::rename(src, dest) {
        // Cross-device rename fallback.
        fs::copy(src, dest).with_context(|| format!("failed to install {}: {err}", dest.display()))?;
        let _ = fs::remove_file(src);
    }
    Ok(())
}

/// Returns human-readable GPU tier recommendation for a PCI vendor ID.
pub fn recommended_summary_for_vendor(vendor_id: u32) -> &'static str {
    match vendor_id {
        0x10DE => uu_i18n::text("NVIDIA 独显：推荐 RealPLKSR / ArtCNN R8F64 + RIFE AI 补帧 + RTX VSR / Video HDR"),
        0x1002 => uu_i18n::text("AMD 显卡：推荐安装 DirectML 引擎 + ArtCNN R8F64 / RealPLKSR + RIFE AI 补帧"),
        0x8086 => uu_i18n::text("Intel 显卡：核显推荐 ArtCNN C4F16（51 KB 免引擎直跑）；Arc 独显可加装 DirectML + ArtCNN R8F64 / RIFE"),
        _ => uu_i18n::text("通用 GPU：推荐先下载 ArtCNN C4F16（51 KB 免引擎实时超分），独显可按需加装 DirectML 与 RIFE"),
    }
}

/// Loads installed `<app_dir>/ai/` runtime, SR/VFI models, and ArtCNN-C4F16
/// shader weights into the native GPU enhancement engine (hot-reloaded by both
/// Client and Host pipelines). Safe and cheap to call on startup and whenever
/// model files or selection change.
pub fn sync_to_native_engine(root: &Path, sr_model_file: &str, vfi_model_file: &str) {
    let runtime = resolve_runtime_library(root);
    let sr_model = resolve_sr_model_path(root, sr_model_file);
    let vfi_model = resolve_vfi_model_path(root, vfi_model_file);
    let cache = engine_cache_dir(root);
    let _ = fs::create_dir_all(&cache);

    let artcnn_weights = resolve_artcnn_c4f16_path(root).and_then(|path| {
        let bytes = fs::read(&path).ok()?;
        match uu_media::enhance::parse_artcnn_c4f16_weights(&bytes) {
            Ok(w) => Some(w),
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "failed to parse ArtCNN_C4F16_DN.onnx weights");
                None
            }
        }
    });

    uu_media::enhance::sync_native_ai_assets(
        runtime.as_deref().and_then(Path::to_str),
        sr_model.as_deref().and_then(Path::to_str),
        vfi_model.as_deref().and_then(Path::to_str),
        cache.to_str(),
        artcnn_weights.as_deref(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::DeflateEncoder, Compression};

    #[test]
    fn candidate_urls_expand_github_huggingface_and_keep_nuget_direct() {
        let gh = candidate_urls(
            "https://github.com/Artoriuz/ArtCNN/releases/download/v1.6.2/ArtCNN_C4F16_DN.onnx",
            MirrorPreference::MirrorFirst,
            None,
        );
        assert!(gh[0].starts_with("https://ghfast.top/https://github.com/"));
        assert_eq!(
            gh.last().unwrap(),
            "https://github.com/Artoriuz/ArtCNN/releases/download/v1.6.2/ArtCNN_C4F16_DN.onnx"
        );

        let hf = candidate_urls(
            "https://huggingface.co/t9749/rife-4.25-lite-onnx/resolve/main/rife_v425lite.onnx",
            MirrorPreference::MirrorFirst,
            None,
        );
        assert_eq!(
            hf,
            vec![
                "https://hf-mirror.com/t9749/rife-4.25-lite-onnx/resolve/main/rife_v425lite.onnx",
                "https://huggingface.co/t9749/rife-4.25-lite-onnx/resolve/main/rife_v425lite.onnx",
            ]
        );

        let nuget = candidate_urls(
            "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.20.1/microsoft.ml.onnxruntime.directml.1.20.1.nupkg",
            MirrorPreference::MirrorFirst,
            None,
        );
        assert_eq!(nuget.len(), 1);
    }

    #[test]
    fn extract_zip_entry_reads_deflated_nupkg_payload_into_centralized_ai_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ai_dir = tmp.path().join("ai");
        ensure_layout(&ai_dir).unwrap();

        // Construct a minimal valid deflated ZIP containing runtimes/win-x64/native/onnxruntime.dll.
        let payload = b"MZ_FAKE_ONNXRUNTIME_DIRECTML_DLL_PAYLOAD_1234567890";
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let entry_name = b"runtimes/win-x64/native/onnxruntime.dll";
        let mut zip = Vec::new();
        // Local file header
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&8u16.to_le_bytes()); // deflate
        zip.extend_from_slice(&0u32.to_le_bytes()); // mod time/date
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
        zip.extend_from_slice(entry_name);
        zip.extend_from_slice(&compressed);

        let cd_offset = zip.len() as u32;
        // Central directory header
        zip.extend_from_slice(b"PK\x01\x02");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        zip.extend_from_slice(entry_name);
        let cd_size = (zip.len() as u32) - cd_offset;

        // End of central directory
        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let nupkg_path = tmp.path().join("ort.nupkg");
        fs::write(&nupkg_path, &zip).unwrap();

        let dest = runtimes_dir(&ai_dir).join("directml").join("onnxruntime.dll");
        extract_zip_entry(&nupkg_path, "runtimes/win-x64/native/onnxruntime.dll", &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[test]
    fn import_resolve_and_delete_models_under_centralized_ai_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ai_dir = tmp.path().join("ai");
        ensure_layout(&ai_dir).unwrap();

        let src = tmp.path().join("ArtCNN_C4F16_DN.onnx");
        fs::write(&src, b"ONNX_DUMMY_MODEL").unwrap();
        let installed = import_local_file(&ai_dir, AssetKind::SuperResolution, &src).unwrap();
        assert!(installed.starts_with(sr_models_dir(&ai_dir)));
        assert_eq!(resolve_artcnn_c4f16_path(&ai_dir), Some(installed.clone()));
        assert_eq!(resolve_sr_model_path(&ai_dir, ""), Some(installed.clone()));
        assert_eq!(list_installed_models(&ai_dir, AssetKind::SuperResolution).len(), 1);

        // Path traversal is rejected.
        assert!(!is_safe_model_filename("../evil.onnx"));
        assert!(!is_safe_model_filename("sub/model.onnx"));
        assert!(is_safe_model_filename("ArtCNN_C4F16_DN.onnx"));

        delete_asset_file(&ai_dir, &installed).unwrap();
        assert_eq!(resolve_artcnn_c4f16_path(&ai_dir), None);
    }
}

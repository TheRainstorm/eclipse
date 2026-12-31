//! The launcher checks one public stable channel (directly on GitHub or via
//! an HTTPS mirror) and also supports verified offline package upgrades from a
//! local archive. Installation is local and explicit, using the same package
//! installers as a manual complete upgrade.
use anyhow::{anyhow, ensure, Context, Result};
use eframe::egui;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

const API: &str = "https://api.github.com/repos/TheRainstorm/eclipse";
const REPOSITORY: &str = crate::brand::REPOSITORY;
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const CHECK_RETRY: Duration = Duration::from_secs(30 * 60);
const META_LIMIT: usize = 256 * 1024;
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;

pub(crate) const MIRROR_PRESETS: &[(&str, &str)] = &[
    ("ghfast.top", "https://ghfast.top/"),
    ("gh-proxy.com", "https://gh-proxy.com/"),
    ("ghproxy.net", "https://ghproxy.net/"),
];

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateSource {
    /// Try GitHub first; automatically fall back to built-in mirrors when GitHub fails.
    #[default]
    Auto,
    /// Prefer a built-in domestic acceleration mirror, falling back to other mirrors and GitHub.
    MirrorPreset,
    /// Direct GitHub only.
    GitHub,
    /// User-supplied HTTPS mirror prefix or static mirror directory.
    CustomMirror,
}

impl UpdateSource {
    pub const ALL: [Self; 4] = [
        Self::Auto,
        Self::MirrorPreset,
        Self::GitHub,
        Self::CustomMirror,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => uu_i18n::text("自动（优先直连，失败切国内镜像）"),
            Self::MirrorPreset => uu_i18n::text("国内加速镜像（预设）"),
            Self::GitHub => uu_i18n::text("仅 GitHub 直连"),
            Self::CustomMirror => uu_i18n::text("自定义镜像地址"),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UpdateConfig {
    pub source: UpdateSource,
    pub mirror_preset: usize,
    pub custom_mirror_url: String,
}

impl UpdateConfig {
    pub fn preset_index(&self) -> usize {
        if self.mirror_preset < MIRROR_PRESETS.len() {
            self.mirror_preset
        } else {
            0
        }
    }

    pub fn validate(&self) -> Result<()> {
        let trimmed = self.custom_mirror_url.trim();
        if self.source == UpdateSource::CustomMirror || !trimmed.is_empty() {
            if self.source == UpdateSource::CustomMirror && trimmed.is_empty() {
                return Ok(());
            }
            if !trimmed.is_empty() {
                normalize_mirror_base(trimmed)?;
            }
        }
        Ok(())
    }
}

fn normalize_mirror_base(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        "{}",
        uu_i18n::text("请输入自定义镜像地址")
    );
    ensure!(
        trimmed.len() <= 1024,
        "{}",
        uu_i18n::text("自定义镜像地址过长")
    );
    let url = url::Url::parse(trimmed)
        .map_err(|_| anyhow!("{}", uu_i18n::text("自定义镜像地址格式无效")))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{}",
        uu_i18n::text("自定义镜像须为不含凭据和查询参数的 HTTPS 地址")
    );
    let mut normalized = url.to_string();
    if !normalized.ends_with('/') {
        normalized.push('/');
    }
    Ok(normalized)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DownloadRoute {
    GitHub,
    GitHubProxy { label: String, prefix: String },
    StaticMirror { label: String, base: String },
}

impl DownloadRoute {
    fn label(&self) -> &str {
        match self {
            Self::GitHub => "GitHub",
            Self::GitHubProxy { label, .. } | Self::StaticMirror { label, .. } => label,
        }
    }

    fn latest_sums_url(&self) -> String {
        match self {
            Self::GitHub => format!("{REPOSITORY}/releases/latest/download/SHA256SUMS"),
            Self::GitHubProxy { prefix, .. } => {
                format!("{prefix}{REPOSITORY}/releases/latest/download/SHA256SUMS")
            }
            Self::StaticMirror { base, .. } => format!("{base}SHA256SUMS"),
        }
    }

    fn download_urls(&self, tag: &str, name: &str) -> Vec<String> {
        match self {
            Self::GitHub => vec![format!("{REPOSITORY}/releases/download/{tag}/{name}")],
            Self::GitHubProxy { prefix, .. } => {
                vec![format!(
                    "{prefix}{REPOSITORY}/releases/download/{tag}/{name}"
                )]
            }
            Self::StaticMirror { base, .. } => {
                vec![format!("{base}{name}"), format!("{base}{tag}/{name}")]
            }
        }
    }
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Clone)]
enum Payload {
    GitHub {
        archive: Asset,
        sums: Asset,
    },
    Mirror {
        archive_name: String,
        archive_sha256: String,
        route: DownloadRoute,
    },
}

#[derive(Clone)]
struct Offer {
    tag: String,
    payload: Option<Payload>,
    in_app: bool,
    source_label: String,
}

#[derive(Clone)]
enum CheckOutcome {
    Available(Offer),
    Current {
        latest_tag: Option<String>,
        source_label: String,
    },
}

impl Offer {
    fn release_url(&self) -> String {
        format!("{REPOSITORY}/releases/tag/{}", self.tag)
    }

    fn version_text(&self) -> &str {
        self.tag.strip_prefix('v').unwrap_or(&self.tag)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct OfflinePackageInfo {
    client_version: String,
    service_version: String,
    source_commit: String,
    file_count: usize,
}

#[derive(Clone, Debug)]
struct OfflineCandidate {
    path: PathBuf,
    file_name: String,
    size: u64,
    info: OfflinePackageInfo,
}

#[derive(Clone, Default)]
struct InstallProgress {
    stage: String,
    received: u64,
    total: Option<u64>,
    bytes_per_sec: f64,
}

fn platform() -> Option<(&'static str, &'static str, u8, &'static str)> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    return Some(("windows-x64", "zip", 5, "x86_64-pc-windows-gnu"));
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Some(("linux-x86_64", "tar.gz", 4, "x86_64-unknown-linux-gnu"));
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    return None;
}

fn newer(
    release: Release,
    installed: &Version,
    platform: Option<(&str, &str)>,
) -> Result<CheckOutcome> {
    if release.draft || release.prerelease {
        return Ok(CheckOutcome::Current {
            latest_tag: None,
            source_label: "GitHub".into(),
        });
    }
    let tag = release.tag_name;
    let version = Version::parse(
        tag.strip_prefix('v')
            .context("Release tag must start with v")?,
    )?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "Invalid stable release tag"
    );
    if version.cmp_precedence(installed).is_le() {
        return Ok(CheckOutcome::Current {
            latest_tag: Some(tag),
            source_label: "GitHub".into(),
        });
    }
    let get = |name: &str, maximum: u64| -> Option<Asset> {
        let mut matches = release.assets.iter().filter(|a| a.name == name);
        let asset = matches.next()?;
        (matches.next().is_none()
            && asset.state == "uploaded"
            && (1..=maximum).contains(&asset.size))
        .then(|| asset.clone())
    };
    let payload = platform.and_then(|(kind, extension)| {
        Some(Payload::GitHub {
            archive: get(&format!("eclipse-{kind}-{tag}.{extension}"), MAX_ARCHIVE)?,
            sums: get("SHA256SUMS", META_LIMIT as u64)?,
        })
    });
    Ok(CheckOutcome::Available(Offer {
        tag,
        payload,
        in_app: false,
        source_label: "GitHub".into(),
    }))
}

fn offer_from_sums(
    file: &[u8],
    installed: &Version,
    platform: Option<(&str, &str)>,
    route: DownloadRoute,
) -> Result<CheckOutcome> {
    let source_label = route.label().to_owned();
    let Some((kind, extension)) = platform else {
        return Ok(CheckOutcome::Current {
            latest_tag: None,
            source_label,
        });
    };
    let prefix = format!("eclipse-{kind}-v");
    let suffix = format!(".{extension}");
    let mut found: Option<(Version, String, String, String)> = None;
    for line in std::str::from_utf8(file)?
        .lines()
        .filter(|s| !s.trim().is_empty())
    {
        let fields: Vec<_> = line.split_whitespace().collect();
        ensure!(
            fields.len() == 2 && hash(fields[0], 64),
            "Malformed release checksum list"
        );
        let name = fields[1].trim_start_matches('*');
        if let Some(middle) = name.strip_prefix(&prefix).and_then(|s| s.strip_suffix(&suffix)) {
            let version = Version::parse(middle).context("Invalid version in SHA256SUMS")?;
            ensure!(
                version.pre.is_empty() && version.build.is_empty(),
                "Non-stable version in SHA256SUMS"
            );
            ensure!(found.is_none(), "Duplicate platform entry in SHA256SUMS");
            found = Some((
                version,
                format!("v{middle}"),
                name.to_owned(),
                fields[0].to_ascii_lowercase(),
            ));
        }
    }
    let Some((version, tag, archive_name, archive_sha256)) = found else {
        anyhow::bail!("Platform archive missing from SHA256SUMS");
    };
    if version.cmp_precedence(installed).is_le() {
        return Ok(CheckOutcome::Current {
            latest_tag: Some(tag),
            source_label,
        });
    }
    Ok(CheckOutcome::Available(Offer {
        tag,
        payload: Some(Payload::Mirror {
            archive_name,
            archive_sha256,
            route,
        }),
        in_app: false,
        source_label,
    }))
}

fn github() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!(
            "Eclipse/",
            env!("CARGO_PKG_VERSION"),
            " release update"
        ))
        .https_only(true)
        .connect_timeout(Duration::from_secs(6))
        .read_timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5
                && attempt.url().scheme() == "https"
                && matches!(
                    attempt.url().host_str(),
                    Some(
                        "api.github.com"
                            | "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.error("Unexpected redirect from the GitHub release service")
            }
        }))
        .build()?)
}

fn mirror_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!(
            "Eclipse/",
            env!("CARGO_PKG_VERSION"),
            " release update"
        ))
        .https_only(true)
        .connect_timeout(Duration::from_secs(7))
        .read_timeout(Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5
                && attempt.url().scheme() == "https"
                && attempt.url().username().is_empty()
                && attempt.url().password().is_none()
            {
                attempt.follow()
            } else {
                attempt.error("Mirror redirect rejected")
            }
        }))
        .build()?)
}

fn builtin_mirror_routes(preferred: usize) -> Vec<DownloadRoute> {
    let mut order: Vec<usize> = Vec::with_capacity(MIRROR_PRESETS.len());
    if preferred < MIRROR_PRESETS.len() {
        order.push(preferred);
    }
    for index in 0..MIRROR_PRESETS.len() {
        if !order.contains(&index) {
            order.push(index);
        }
    }
    order
        .into_iter()
        .map(|i| {
            let (label, prefix) = MIRROR_PRESETS[i];
            DownloadRoute::GitHubProxy {
                label: label.to_owned(),
                prefix: prefix.to_owned(),
            }
        })
        .collect()
}

fn custom_mirror_routes(raw: &str) -> Result<Vec<DownloadRoute>> {
    let base = normalize_mirror_base(raw)?;
    let label = url::Url::parse(&base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "自定义镜像".into());
    Ok(vec![
        DownloadRoute::GitHubProxy {
            label: label.clone(),
            prefix: base.clone(),
        },
        DownloadRoute::StaticMirror { label, base },
    ])
}

async fn metadata(request: reqwest::RequestBuilder, limit: usize) -> Result<Vec<u8>> {
    let mut response = request
        .timeout(Duration::from_secs(16))
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        response.content_length().is_none_or(|n| n <= limit as u64),
        "Release metadata is too large"
    );
    let mut data = Vec::new();
    while let Some(part) = response.chunk().await? {
        ensure!(
            part.len() <= limit - data.len(),
            "Release metadata is too large"
        );
        data.extend_from_slice(&part);
    }
    Ok(data)
}

fn request(client: &reqwest::Client, route: &str) -> reqwest::RequestBuilder {
    client
        .get(format!("{API}/{route}"))
        .header("Accept", "application/vnd.github+json")
}

fn hash(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|c| c.is_ascii_hexdigit())
}

fn github_sha(asset: &Asset) -> Result<Option<&str>> {
    let Some(value) = asset.digest.as_deref() else {
        return Ok(None);
    };
    let hex = value
        .strip_prefix("sha256:")
        .context("Unrecognized GitHub digest algorithm")?;
    ensure!(hash(hex, 64), "Invalid GitHub asset digest");
    Ok(Some(hex))
}

fn expect_hash(asset: &Asset, actual: &str) -> Result<()> {
    if let Some(expected) = github_sha(asset)? {
        ensure!(
            expected.eq_ignore_ascii_case(actual),
            "GitHub asset digest differs from download"
        );
    }
    Ok(())
}

fn checksum(file: &[u8], name: &str) -> Result<String> {
    let mut digest = None;
    for line in std::str::from_utf8(file)?
        .lines()
        .filter(|s| !s.trim().is_empty())
    {
        let fields: Vec<_> = line.split_whitespace().collect();
        ensure!(
            fields.len() == 2 && hash(fields[0], 64),
            "Malformed release checksum list"
        );
        if fields[1].trim_start_matches('*') == name {
            ensure!(digest.is_none(), "Duplicate platform checksum");
            digest = Some(fields[0].to_ascii_lowercase());
        }
    }
    digest.context("Platform checksum is missing")
}

async fn download_from_url(
    client: &reqwest::Client,
    url: &str,
    expected_size: Option<u64>,
    expected_sha256: &str,
    path: &Path,
    source_label: &str,
    progress: &Arc<Mutex<InstallProgress>>,
    ctx: &egui::Context,
) -> Result<()> {
    let _ = fs::remove_file(path);
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .await?
        .error_for_status()?;
    let content_length = response.content_length();
    if let Some(size) = expected_size {
        ensure!(
            content_length.is_none_or(|n| n == size),
            "Release download size differs"
        );
    } else {
        ensure!(
            content_length.is_none_or(|n| (1..=MAX_ARCHIVE).contains(&n)),
            "Release download size out of bounds"
        );
    }
    let total = expected_size.or(content_length);
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut sha = Sha256::new();
    let mut received: u64 = 0;
    let started = Instant::now();
    let mut last_report = Instant::now() - Duration::from_secs(1);
    {
        let mut p = progress.lock().unwrap();
        p.stage = uu_i18n::format!("正在通过 {} 下载更新…", source_label);
        p.received = 0;
        p.total = total;
        p.bytes_per_sec = 0.0;
    }
    ctx.request_repaint();

    let max_bytes = expected_size.unwrap_or(MAX_ARCHIVE);
    while let Some(part) = response.chunk().await? {
        received += part.len() as u64;
        ensure!(received <= max_bytes, "Release download is too large");
        file.write_all(&part)?;
        sha.update(&part);
        if last_report.elapsed() >= Duration::from_millis(120) {
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let mut p = progress.lock().unwrap();
            p.received = received;
            p.total = total;
            p.bytes_per_sec = received as f64 / elapsed;
            last_report = Instant::now();
            ctx.request_repaint();
        }
    }
    if let Some(size) = expected_size {
        ensure!(received == size, "Incomplete release download");
    } else {
        ensure!(received > 0, "Empty release download");
    }
    let actual = format!("{:x}", sha.finalize());
    ensure!(
        actual == expected_sha256,
        "Release archive SHA-256 differs from SHA256SUMS"
    );
    file.sync_all()?;
    Ok(())
}

async fn download_via_routes(
    routes: &[DownloadRoute],
    tag: &str,
    archive_name: &str,
    expected_size: Option<u64>,
    expected_sha256: &str,
    path: &Path,
    progress: &Arc<Mutex<InstallProgress>>,
    ctx: &egui::Context,
) -> Result<String> {
    let gh = github()?;
    let mc = mirror_client()?;
    let mut last_error: Option<anyhow::Error> = None;
    for route in routes {
        let client = match route {
            DownloadRoute::GitHub => &gh,
            _ => &mc,
        };
        for url in route.download_urls(tag, archive_name) {
            match download_from_url(
                client,
                &url,
                expected_size,
                expected_sha256,
                path,
                route.label(),
                progress,
                ctx,
            )
            .await
            {
                Ok(()) => return Ok(route.label().to_owned()),
                Err(err) => {
                    let _ = fs::remove_file(path);
                    last_error = Some(err.context(format!("下载源 {} 失败", route.label())));
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("没有可用的下载源")))
}

#[derive(Deserialize)]
struct Package {
    source_commit: String,
    format_version: u8,
    target: String,
    #[serde(default)]
    client_version: String,
}

fn package(path: &Path) -> Result<Package> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "Package manifest is not a regular file"
    );
    let mut bytes = Vec::new();
    File::open(path)?
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 64 * 1024, "Package manifest is too large");
    let p: Package = serde_json::from_slice(&bytes)?;
    let (_, _, format, target) = platform().context("No package for this platform")?;
    ensure!(
        p.format_version == format && p.target == target && hash(&p.source_commit, 40),
        "Incompatible package manifest"
    );
    Ok(p)
}

#[derive(Debug)]
struct Installation {
    lock_dir: PathBuf,
    destination: PathBuf,
    manifest: PathBuf,
}

fn installation(executable: &Path, running: &str) -> Result<Installation> {
    let release = executable
        .parent()
        .context("Application directory is unknown")?;
    ensure!(
        package(&release.join("version.json"))?.source_commit == running,
        "The installed package does not match the running launcher"
    );
    #[cfg(target_os = "windows")]
    {
        ensure!(
            executable.file_name().and_then(|n| n.to_str()) == Some("eclipse.exe")
                && release.parent().is_some(),
            "This launcher is not a Windows Eclipse package"
        );
        return Ok(Installation {
            lock_dir: release.into(),
            destination: release.into(),
            manifest: release.join("version.json"),
        });
    }
    #[cfg(target_os = "linux")]
    {
        let releases = release
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "releases"));
        let base = releases
            .and_then(Path::parent)
            .filter(|p| p.file_name().is_some_and(|n| n == "eclipse"));
        let base = base.context("Eclipse was not installed using the Linux package installer")?;
        let prefix = base
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == "opt"))
            .and_then(Path::parent)
            .context("Eclipse installation prefix is unknown")?;
        ensure!(
            executable.file_name().is_some_and(|n| n == "eclipse")
                && release.file_name().is_some_and(|n| {
                    n.to_str().is_some_and(|n| {
                        n == &running[..12] || n.starts_with(&format!("{}-plugins-", &running[..12]))
                    })
                })
                && fs::canonicalize(base.join("current"))? == release,
            "Only the current installed Eclipse can update this prefix"
        );
        return Ok(Installation {
            lock_dir: base.into(),
            destination: prefix.into(),
            manifest: base.join("current/version.json"),
        });
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    anyhow::bail!("This platform does not support installing Eclipse packages")
}

fn current_installation() -> Result<Installation> {
    let executable = std::env::current_exe()?;
    #[cfg(target_os = "linux")]
    let executable = fs::canonicalize(executable)?;
    installation(&executable, env!("UU_BUILD_COMMIT"))
}

async fn check_github_direct(current: &Version) -> Result<CheckOutcome> {
    let client = github()?;
    let response = metadata(request(&client, "releases/latest"), META_LIMIT).await?;
    newer(
        serde_json::from_slice(&response)?,
        current,
        platform().map(|(p, e, _, _)| (p, e)),
    )
}

async fn check_github_head_fallback(current: &Version) -> Result<CheckOutcome> {
    let client = github()?;
    let response = client
        .head(format!("{REPOSITORY}/releases/latest"))
        .timeout(Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?;
    let tag_name = release_tag(response.url())
        .map(str::to_owned)
        .context("Unrecognized GitHub release redirect")?;
    newer(
        Release {
            tag_name,
            draft: false,
            prerelease: false,
            assets: vec![],
        },
        current,
        None,
    )
}

async fn check_via_mirrors(current: &Version, routes: &[DownloadRoute]) -> Result<CheckOutcome> {
    let client = mirror_client()?;
    let plat = platform().map(|(p, e, _, _)| (p, e));
    let mut last_error: Option<anyhow::Error> = None;
    for route in routes {
        let url = route.latest_sums_url();
        match metadata(client.get(&url), META_LIMIT).await {
            Ok(bytes) => match offer_from_sums(&bytes, current, plat, route.clone()) {
                Ok(outcome) => return Ok(outcome),
                Err(err) => last_error = Some(err.context(format!("镜像 {} 清单无效", route.label()))),
            },
            Err(err) => last_error = Some(err.context(format!("无法访问镜像 {}", route.label()))),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("没有可用的镜像源")))
}

async fn check(config: UpdateConfig) -> Result<CheckOutcome> {
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let mut update = match config.source {
        UpdateSource::GitHub => match check_github_direct(&current).await {
            Ok(outcome) => outcome,
            Err(api_error) => match check_github_head_fallback(&current).await {
                Ok(outcome) => outcome,
                Err(_) => return Err(api_error),
            },
        },
        UpdateSource::Auto => match check_github_direct(&current).await {
            Ok(outcome) => outcome,
            Err(api_error) => {
                let mirrors = builtin_mirror_routes(config.preset_index());
                match check_via_mirrors(&current, &mirrors).await {
                    Ok(outcome) => outcome,
                    Err(_) => match check_github_head_fallback(&current).await {
                        Ok(outcome) => outcome,
                        Err(_) => return Err(api_error),
                    },
                }
            }
        },
        UpdateSource::MirrorPreset => {
            let mirrors = builtin_mirror_routes(config.preset_index());
            match check_via_mirrors(&current, &mirrors).await {
                Ok(outcome) => outcome,
                Err(mirror_err) => match check_github_direct(&current).await {
                    Ok(outcome) => outcome,
                    Err(_) => return Err(mirror_err),
                },
            }
        }
        UpdateSource::CustomMirror => {
            let routes = custom_mirror_routes(&config.custom_mirror_url)?;
            check_via_mirrors(&current, &routes).await?
        }
    };
    if let CheckOutcome::Available(offer) = &mut update {
        offer.in_app = offer.payload.is_some() && current_installation().is_ok();
    }
    Ok(update)
}

fn release_tag(url: &url::Url) -> Option<&str> {
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let tag = url
        .path()
        .strip_prefix("/TheRainstorm/eclipse/releases/tag/")?;
    let version = Version::parse(tag.strip_prefix('v')?).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(tag)
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

fn run_helper(
    mode: &str,
    archive: &Path,
    destination: Option<&Path>,
    expected_revision: Option<&str>,
    expected_version: Option<&str>,
) -> Result<String> {
    use std::process::Command;
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new("python3");
        command
            .args(["-I", "-c", include_str!("software_update/linux.py")])
            .arg(mode)
            .arg(archive)
            .arg(destination.map(|p| p.as_os_str()).unwrap_or_default())
            .arg(expected_revision.unwrap_or_default())
            .arg(expected_version.unwrap_or_default());
        command
    };
    #[cfg(target_os = "windows")]
    let mut command = {
        use base64::Engine as _;
        use std::{
            ffi::OsString,
            os::windows::{ffi::OsStringExt, process::CommandExt},
        };
        let mut buffer = vec![0u16; 32768];
        let len = unsafe {
            windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
                buffer.as_mut_ptr(),
                buffer.len() as u32,
            )
        } as usize;
        ensure!(
            len > 0 && len < buffer.len(),
            "Cannot locate Windows PowerShell"
        );
        let powershell = PathBuf::from(OsString::from_wide(&buffer[..len]))
            .join("WindowsPowerShell/v1.0/powershell.exe");
        let code = base64::engine::general_purpose::STANDARD.encode(
            include_str!("software_update/windows.ps1")
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        ensure!(
            code.len() < 24_000,
            "Update bootstrap exceeds Windows command line budget"
        );
        let mut command = Command::new(powershell);
        command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand",
                &code,
            ])
            .creation_flags(0x0800_0000)
            .env("ECLIPSE_UPDATE_MODE", mode)
            .env("ECLIPSE_UPDATE_ARCHIVE", archive)
            .env(
                "ECLIPSE_UPDATE_DESTINATION",
                destination.map(|p| p.as_os_str()).unwrap_or_default(),
            )
            .env("ECLIPSE_UPDATE_REVISION", expected_revision.unwrap_or_default())
            .env("ECLIPSE_UPDATE_VERSION", expected_version.unwrap_or_default());
        command
    };
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let mut command = Command::new("");
    let output = command
        .output()
        .context("Cannot start the package installer")?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let detail: String = message
            .trim()
            .chars()
            .take(1000)
            .filter(|c| !c.is_control() || *c == '\n')
            .collect();
        return Err(anyhow!("{} ({})", detail, output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn apply(
    install: &Installation,
    archive: &Path,
    expected_revision: Option<&str>,
    expected_version: Option<&str>,
) -> Result<()> {
    run_helper(
        "install",
        archive,
        Some(&install.destination),
        expected_revision,
        expected_version,
    )?;
    let installed = package(&install.manifest)?;
    if let Some(revision) = expected_revision {
        ensure!(
            installed.source_commit == revision,
            "Installer did not activate the verified release"
        );
    }
    if let Some(version) = expected_version {
        ensure!(
            installed.client_version == version,
            "Installer did not activate the expected release version"
        );
    }
    Ok(())
}

fn inspect_offline_archive(path: &Path) -> Result<OfflineCandidate> {
    let (_, ext, _, _) = platform().context("No package for this platform")?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid archive filename")?
        .to_owned();
    ensure!(
        file_name
            .to_ascii_lowercase()
            .ends_with(&format!(".{ext}")),
        "{}",
        uu_i18n::format!("请选择当前平台的 .{} 安装包", ext)
    );
    let meta = fs::metadata(path).context("无法读取所选安装包")?;
    ensure!(meta.is_file(), "所选路径不是普通文件");
    let size = meta.len();
    ensure!(
        (1..=MAX_ARCHIVE).contains(&size),
        "安装包大小异常（须为 1 B – 256 MB）"
    );
    let stdout = run_helper("inspect", path, None, None, None)?;
    let info: OfflinePackageInfo =
        serde_json::from_str(&stdout).context("无法解析安装包清单信息")?;
    ensure!(
        hash(&info.source_commit, 40),
        "安装包中的提交哈希无效"
    );
    Ok(OfflineCandidate {
        path: path.to_path_buf(),
        file_name,
        size,
        info,
    })
}

fn install_offline(candidate: OfflineCandidate) -> Result<String> {
    let initial = current_installation()?;
    let lock_path = initial.lock_dir.join(".eclipse-update.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("Another Eclipse update is already in progress")?;
    // Re-inspect right before installing to avoid TOCTOU swaps.
    let verified = inspect_offline_archive(&candidate.path)?;
    ensure!(
        verified.info.source_commit == candidate.info.source_commit,
        "安装包内容在确认后发生变化，已中止安装"
    );
    let latest = current_installation()?;
    ensure!(
        initial.manifest == latest.manifest && initial.destination == latest.destination,
        "The update destination changed"
    );
    apply(
        &latest,
        &candidate.path,
        Some(&verified.info.source_commit),
        None,
    )?;
    let label = if verified.info.client_version.is_empty() {
        verified.info.source_commit[..12].to_owned()
    } else {
        format!(
            "v{} ({})",
            verified.info.client_version,
            &verified.info.source_commit[..12]
        )
    };
    Ok(label)
}

async fn install_online(
    offer: Offer,
    config: UpdateConfig,
    progress: Arc<Mutex<InstallProgress>>,
    ctx: egui::Context,
) -> Result<()> {
    let initial = current_installation()?;
    let lock_path = initial.lock_dir.join(".eclipse-update.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context("Another Eclipse update is already in progress")?;
    let payload = offer
        .payload
        .as_ref()
        .context("No matching verified package for this platform")?;

    let stage = tempfile::Builder::new()
        .prefix("eclipse-update-")
        .tempdir()?;

    match payload {
        Payload::GitHub { archive, sums } => {
            {
                let mut p = progress.lock().unwrap();
                p.stage = uu_i18n::text("正在校验发布信息与摘要…").into();
            }
            ctx.request_repaint();
            let client = github()?;
            let bytes = metadata(
                request(&client, &format!("commits/{}", offer.tag)),
                META_LIMIT,
            )
            .await?;
            let commit: Commit = serde_json::from_slice(&bytes)?;
            ensure!(
                hash(&commit.sha, 40),
                "Release tag did not resolve to a commit"
            );
            let sums_url = DownloadRoute::GitHub.download_urls(&offer.tag, &sums.name);
            let bytes = metadata(client.get(&sums_url[0]), META_LIMIT).await?;
            ensure!(
                bytes.len() as u64 == sums.size,
                "Release checksum list size differs"
            );
            expect_hash(sums, &format!("{:x}", Sha256::digest(&bytes)))?;
            let expected = checksum(&bytes, &archive.name)?;
            expect_hash(archive, &expected)?;

            let mut routes = Vec::new();
            match config.source {
                UpdateSource::GitHub => routes.push(DownloadRoute::GitHub),
                UpdateSource::Auto => {
                    routes.push(DownloadRoute::GitHub);
                    routes.extend(builtin_mirror_routes(config.preset_index()));
                }
                UpdateSource::MirrorPreset => {
                    routes.extend(builtin_mirror_routes(config.preset_index()));
                    routes.push(DownloadRoute::GitHub);
                }
                UpdateSource::CustomMirror => {
                    routes.extend(custom_mirror_routes(&config.custom_mirror_url)?);
                }
            }
            let archive_path = stage.path().join(&archive.name);
            download_via_routes(
                &routes,
                &offer.tag,
                &archive.name,
                Some(archive.size),
                &expected,
                &archive_path,
                &progress,
                &ctx,
            )
            .await?;
            {
                let mut p = progress.lock().unwrap();
                p.stage = uu_i18n::text("正在解压并安装更新…").into();
            }
            ctx.request_repaint();
            let latest = current_installation()?;
            ensure!(
                initial.manifest == latest.manifest && initial.destination == latest.destination,
                "The update destination changed"
            );
            apply(
                &latest,
                &archive_path,
                Some(&commit.sha),
                Some(offer.version_text()),
            )
        }
        Payload::Mirror {
            archive_name,
            archive_sha256,
            route,
        } => {
            // Opportunistically cross-check commit SHA with GitHub API if reachable,
            // without failing when GitHub is blocked in the user's network.
            let github_commit = async {
                let client = github().ok()?;
                let bytes = metadata(
                    request(&client, &format!("commits/{}", offer.tag)),
                    META_LIMIT,
                )
                .await
                .ok()?;
                let commit: Commit = serde_json::from_slice(&bytes).ok()?;
                hash(&commit.sha, 40).then_some(commit.sha)
            }
            .await;

            let mut routes = vec![route.clone()];
            if !matches!(config.source, UpdateSource::CustomMirror) {
                for extra in builtin_mirror_routes(config.preset_index()) {
                    if !routes.contains(&extra) {
                        routes.push(extra);
                    }
                }
                if !routes.contains(&DownloadRoute::GitHub) {
                    routes.push(DownloadRoute::GitHub);
                }
            }
            let archive_path = stage.path().join(archive_name);
            download_via_routes(
                &routes,
                &offer.tag,
                archive_name,
                None,
                archive_sha256,
                &archive_path,
                &progress,
                &ctx,
            )
            .await?;
            {
                let mut p = progress.lock().unwrap();
                p.stage = uu_i18n::text("正在校验并安装更新…").into();
            }
            ctx.request_repaint();
            let latest = current_installation()?;
            ensure!(
                initial.manifest == latest.manifest && initial.destination == latest.destination,
                "The update destination changed"
            );
            apply(
                &latest,
                &archive_path,
                github_commit.as_deref(),
                Some(offer.version_text()),
            )
        }
    }
}

#[derive(Default)]
pub(super) struct Updates {
    state: State,
    next: Option<Instant>,
    job: Option<mpsc::Receiver<Completion>>,
    progress: Arc<Mutex<InstallProgress>>,
    offline_state: OfflineState,
    offline_job: Option<mpsc::Receiver<OfflineCompletion>>,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Checking,
    Current {
        latest_tag: Option<String>,
        source_label: String,
    },
    Available(Offer),
    Installing,
    Installed(String),
    CheckError(String),
    InstallError(Offer, String),
}

#[derive(Default)]
enum OfflineState {
    #[default]
    Idle,
    Picking,
    Ready(OfflineCandidate),
    Installing(String),
    Installed(String),
    Error(String),
}

enum Completion {
    Checked(Result<CheckOutcome>),
    Installed(Offer, Result<()>),
}

enum OfflineCompletion {
    Cancelled,
    Inspected(Result<OfflineCandidate>),
    Installed(Result<String>),
}

fn background<T: Send + 'static>(
    ctx: &egui::Context,
    task: impl std::future::Future<Output = T> + Send + 'static,
) -> mpsc::Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create software update runtime");
        let _ = sender.send(runtime.block_on(task));
        ctx.request_repaint();
    });
    receiver
}

fn format_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

impl Updates {
    pub fn version(&self) -> Option<&str> {
        match &self.state {
            State::Available(offer) | State::InstallError(offer, _) => Some(&offer.tag),
            _ => None,
        }
    }

    fn start_check(&mut self, ctx: &egui::Context, config: &UpdateConfig) {
        self.state = State::Checking;
        let config = config.clone();
        self.job = Some(background(ctx, async move {
            Completion::Checked(check(config).await)
        }));
    }

    #[cfg(windows)]
    pub(super) fn installing(&self) -> bool {
        matches!(self.state, State::Installing)
            || matches!(self.offline_state, OfflineState::Installing(_))
    }

    pub fn tick(&mut self, ctx: &egui::Context, config: &UpdateConfig) {
        if let Some(job) = &self.offline_job {
            match job.try_recv() {
                Ok(result) => {
                    self.offline_job = None;
                    self.offline_state = match result {
                        OfflineCompletion::Cancelled => OfflineState::Idle,
                        OfflineCompletion::Inspected(Ok(candidate)) => {
                            OfflineState::Ready(candidate)
                        }
                        OfflineCompletion::Inspected(Err(error)) => {
                            OfflineState::Error(format!("{error:#}"))
                        }
                        OfflineCompletion::Installed(Ok(label)) => {
                            self.state = State::Installed(label.clone());
                            OfflineState::Installed(label)
                        }
                        OfflineCompletion::Installed(Err(error)) => {
                            OfflineState::Error(format!("{error:#}"))
                        }
                    };
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.offline_job = None;
                    self.offline_state =
                        OfflineState::Error(uu_i18n::text("离线更新任务意外中断").into());
                }
            }
        }
        if let Some(job) = &self.job {
            let result = match job.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Completion::Checked(Err(anyhow!("Update task ended unexpectedly")))
                }
            };
            self.job = None;
            self.state = match result {
                Completion::Checked(result) => {
                    self.next = Some(
                        Instant::now()
                            + if result.is_err() {
                                CHECK_RETRY
                            } else {
                                CHECK_INTERVAL
                            },
                    );
                    match result {
                        Ok(CheckOutcome::Available(offer)) => State::Available(offer),
                        Ok(CheckOutcome::Current {
                            latest_tag,
                            source_label,
                        }) => State::Current {
                            latest_tag,
                            source_label,
                        },
                        Err(error) => State::CheckError(format!("{error:#}")),
                    }
                }
                Completion::Installed(offer, Ok(())) => State::Installed(offer.tag),
                Completion::Installed(offer, Err(error)) => {
                    State::InstallError(offer, format!("{error:#}"))
                }
            };
        }
        if matches!(self.state, State::Installed(_) | State::InstallError(..)) {
            return;
        }
        let now = Instant::now();
        let next = *self.next.get_or_insert(now + Duration::from_secs(4));
        if now >= next {
            self.start_check(ctx, config);
        } else {
            ctx.request_repaint_after(next.saturating_duration_since(now));
        }
    }

    /// Render the software update and offline upgrade panel.
    /// Returns `true` if `config` was modified by the user and should be persisted.
    pub fn show(&mut self, ui: &mut egui::Ui, config: &mut UpdateConfig) -> bool {
        use uu_i18n::text;
        let mut config_changed = false;
        let busy = self.job.is_some()
            || self.offline_job.is_some()
            || matches!(self.state, State::Installing)
            || matches!(
                self.offline_state,
                OfflineState::Picking | OfflineState::Installing(_)
            );

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong(text("软件更新"));
            ui.weak(uu_i18n::format!("当前版本：v{}", env!("CARGO_PKG_VERSION")));
        });
        ui.add_space(4.0);

        // Download source / mirror selector
        ui.horizontal_wrapped(|ui| {
            ui.label(text("下载源"));
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("update-source-mode")
                    .selected_text(config.source.label())
                    .show_ui(ui, |ui| {
                        for mode in UpdateSource::ALL {
                            if ui
                                .selectable_value(&mut config.source, mode, mode.label())
                                .changed()
                            {
                                config_changed = true;
                            }
                        }
                    });
            });
        });

        if config.source == UpdateSource::MirrorPreset {
            ui.horizontal_wrapped(|ui| {
                ui.label(text("加速节点"));
                let mut preset = config.preset_index();
                ui.add_enabled_ui(!busy, |ui| {
                    egui::ComboBox::from_id_salt("update-mirror-preset")
                        .selected_text(MIRROR_PRESETS[preset].0)
                        .show_ui(ui, |ui| {
                            for (index, (label, _)) in MIRROR_PRESETS.iter().enumerate() {
                                if ui.selectable_value(&mut preset, index, *label).changed() {
                                    config.mirror_preset = preset;
                                    config_changed = true;
                                }
                            }
                        });
                });
            });
            ui.weak(text(
                "通过第三方公益加速节点拉取 GitHub 发布包；所有文件仍会执行 SHA-256 完整性校验。",
            ));
        } else if config.source == UpdateSource::CustomMirror {
            ui.horizontal(|ui| {
                ui.label(text("镜像地址"));
                let response = ui.add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut config.custom_mirror_url)
                        .hint_text("https://ghfast.top/ 或 https://dl.example.com/eclipse/")
                        .desired_width(240.0),
                );
                if response.changed() {
                    config_changed = true;
                }
            });
            if !config.custom_mirror_url.trim().is_empty() {
                if let Err(err) = normalize_mirror_base(&config.custom_mirror_url) {
                    ui.colored_label(
                        crate::theme::palette(ui.visuals()).danger,
                        err.to_string(),
                    );
                } else {
                    ui.weak(text(
                        "支持 GitHub 加速前缀或存放 SHA256SUMS 与安装包的静态 HTTPS 目录。",
                    ));
                }
            } else {
                ui.weak(text(
                    "请输入 HTTPS 镜像地址（支持反代前缀或静态目录）。",
                ));
            }
        }

        ui.add_space(4.0);

        let mut selected = None;
        match &self.state {
            State::Idle => {
                ui.weak(text("启动后会自动检查正式版本更新。"));
            }
            State::Checking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(text("正在检查更新…"));
                });
            }
            State::Current {
                latest_tag,
                source_label,
            } => {
                if let Some(tag) = latest_tag {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(uu_i18n::format!(
                            "当前已是最新版本（最新正式版：{}，来源：{}）",
                            tag,
                            source_label
                        ));
                        ui.hyperlink_to(
                            text("查看发布说明"),
                            format!("{REPOSITORY}/releases/tag/{tag}"),
                        );
                    });
                } else {
                    ui.label(text("没有比当前版本更新的正式版本。"));
                }
            }
            State::Available(offer) | State::InstallError(offer, _) => {
                ui.label(uu_i18n::format!(
                    "有新版本 {}（来源：{}）",
                    &offer.tag,
                    &offer.source_label
                ));
                if let State::InstallError(_, error) = &self.state {
                    ui.colored_label(
                        crate::theme::palette(ui.visuals()).danger,
                        text("安装未完成。"),
                    );
                    ui.collapsing(text("诊断详情"), |ui| {
                        ui.label(error);
                    });
                }
                if offer.in_app {
                    ui.weak(text(
                        "保留配置、设备配对和登录状态。安装后重新打开 Eclipse 即可使用新版。",
                    ));
                } else if offer.payload.is_none() {
                    ui.weak(text(
                        "暂时没有可校验的对应完整包。可以查看发布页，或稍后再检查。",
                    ));
                } else {
                    ui.weak(text("此安装无法应用内更新，请到发布页下载对应完整包。"));
                }
                ui.horizontal_wrapped(|ui| {
                    if offer.in_app
                        && !busy
                        && ui
                            .add(crate::theme::primary_button(text("下载并安装更新")))
                            .clicked()
                    {
                        selected = Some(offer.clone());
                    }
                    ui.hyperlink_to(text("查看发布说明"), offer.release_url());
                });
            }
            State::Installing => {
                let snapshot = self.progress.lock().unwrap().clone();
                ui.horizontal(|ui| {
                    ui.spinner();
                    let label = if snapshot.stage.is_empty() {
                        text("正在下载、校验并安装更新…").to_owned()
                    } else {
                        snapshot.stage.clone()
                    };
                    ui.label(label);
                });
                if let Some(total) = snapshot.total.filter(|&t| t > 0) {
                    let frac = (snapshot.received as f32 / total as f32).clamp(0.0, 1.0);
                    let detail = if snapshot.bytes_per_sec > 1.0 {
                        format!(
                            "{} / {} · {}/s",
                            format_bytes(snapshot.received),
                            format_bytes(total),
                            format_bytes(snapshot.bytes_per_sec as u64)
                        )
                    } else {
                        format!("{} / {}", format_bytes(snapshot.received), format_bytes(total))
                    };
                    ui.add(egui::ProgressBar::new(frac).text(detail));
                } else if snapshot.received > 0 {
                    ui.weak(format_bytes(snapshot.received));
                }
            }
            State::Installed(tag) => {
                #[cfg(not(windows))]
                ui.label(uu_i18n::format!(
                    "{} 已安装。请退出并重新打开 Eclipse。",
                    tag
                ));
                #[cfg(windows)]
                ui.label(uu_i18n::format!(
                    "{} 已安装。可在系统托盘选择「重启软件」以完成更新。",
                    tag
                ));
                #[cfg(windows)]
                ui.weak(text(
                    "如果使用 Windows 后台共享，可在服务管理查看后台版本和更新状态。",
                ));
            }
            State::CheckError(error) => {
                ui.label(text("暂时无法检查更新。"));
                ui.weak(text("如当前网络无法直连 GitHub，可在上方切换「国内加速镜像」，或使用下方「离线更新」。"));
                ui.collapsing(text("诊断详情"), |ui| {
                    ui.label(error);
                });
            }
        }

        if let Some(offer) = selected {
            *self.progress.lock().unwrap() = InstallProgress::default();
            self.state = State::Installing;
            let cfg = config.clone();
            let progress = self.progress.clone();
            let ctx = ui.ctx().clone();
            self.job = Some(background(ui.ctx(), async move {
                let result = install_online(offer.clone(), cfg, progress, ctx).await;
                Completion::Installed(offer, result)
            }));
        } else if !busy && !matches!(self.state, State::Installed(_)) {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add(crate::theme::secondary_button(text("检查更新")))
                    .clicked()
                {
                    self.start_check(ui.ctx(), config);
                }
            });
        }

        // Offline archive upgrade section
        ui.add_space(10.0);
        ui.separator();
        ui.strong(text("离线更新（本地安装包）"));
        ui.weak(text(
            "手动下载完整安装包（Windows .zip / Linux .tar.gz）后，可在此直接选择并一键覆盖安装，保留全部配置与配对，无需手动解压。",
        ));

        let can_install_in_place = current_installation().is_ok();
        let mut pick_offline = false;
        let mut confirm_offline: Option<OfflineCandidate> = None;
        let mut cancel_offline = false;

        match &self.offline_state {
            OfflineState::Idle => {}
            OfflineState::Picking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(text("正在等待选择并校验本地安装包…"));
                });
            }
            OfflineState::Ready(candidate) => {
                let p = crate::theme::palette(ui.visuals());
                egui::Frame::none()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.0, p.border))
                    .rounding(8.0)
                    .inner_margin(egui::Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.label(uu_i18n::format!(
                            "已验证安装包：{}（{}）",
                            &candidate.file_name,
                            format_bytes(candidate.size)
                        ));
                        let ver = if candidate.info.client_version.is_empty() {
                            text("开发包").to_owned()
                        } else {
                            format!("v{}", candidate.info.client_version)
                        };
                        ui.weak(uu_i18n::format!(
                            "包内版本：{} · 提交 {} · {} 个文件 SHA-256 全部一致",
                            ver,
                            &candidate.info.source_commit[..12],
                            candidate.info.file_count
                        ));
                        if !candidate.info.service_version.is_empty() {
                            ui.weak(uu_i18n::format!(
                                "随包后台服务版本：{}",
                                &candidate.info.service_version
                            ));
                        }
                        if candidate.info.source_commit == env!("UU_BUILD_COMMIT") {
                            ui.weak(text(
                                "提示：该安装包与当前运行版本提交相同，仍可选择重新安装。",
                            ));
                        }
                        if !can_install_in_place {
                            ui.colored_label(
                                p.danger,
                                text("当前运行目录不是标准安装包目录，无法原地安装。"),
                            );
                        }
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            if can_install_in_place
                                && !busy
                                && ui
                                    .add(crate::theme::primary_button(text("确认安装离线包")))
                                    .clicked()
                            {
                                confirm_offline = Some(candidate.clone());
                            }
                            if !busy
                                && ui
                                    .add(crate::theme::secondary_button(text("取消")))
                                    .clicked()
                            {
                                cancel_offline = true;
                            }
                        });
                    });
            }
            OfflineState::Installing(name) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(uu_i18n::format!("正在安装离线包 {}…", name));
                });
            }
            OfflineState::Installed(label) => {
                ui.colored_label(
                    crate::theme::palette(ui.visuals()).success,
                    uu_i18n::format!("离线包 {} 安装完成，请重启软件生效。", label),
                );
            }
            OfflineState::Error(error) => {
                ui.colored_label(
                    crate::theme::palette(ui.visuals()).danger,
                    text("离线安装包校验或安装失败。"),
                );
                ui.collapsing(text("诊断详情"), |ui| {
                    ui.label(error);
                });
            }
        }

        if !busy
            && !matches!(
                self.offline_state,
                OfflineState::Ready(_) | OfflineState::Installed(_)
            )
            && !matches!(self.state, State::Installed(_))
        {
            if !can_install_in_place {
                ui.weak(text("仅支持从标准 Eclipse 安装包启动的实例执行离线原地更新。"));
            }
            if ui
                .add_enabled(
                    can_install_in_place,
                    crate::theme::secondary_button(text("选择本地安装包…")),
                )
                .clicked()
            {
                pick_offline = true;
            }
        }

        if cancel_offline {
            self.offline_state = OfflineState::Idle;
        } else if let Some(candidate) = confirm_offline {
            let name = candidate.file_name.clone();
            self.offline_state = OfflineState::Installing(name);
            self.offline_job = Some(background(ui.ctx(), async move {
                let res = tokio::task::spawn_blocking(move || install_offline(candidate))
                    .await
                    .unwrap_or_else(|e| Err(anyhow!("安装线程异常：{e}")));
                OfflineCompletion::Installed(res)
            }));
        } else if pick_offline {
            self.offline_state = OfflineState::Picking;
            let ctx = ui.ctx().clone();
            self.offline_job = Some(background(&ctx, async move {
                let mut dialog = rfd::AsyncFileDialog::new()
                    .set_title(uu_i18n::text("选择 Eclipse 离线安装包"));
                #[cfg(target_os = "windows")]
                {
                    dialog = dialog.add_filter("Eclipse Windows ZIP", &["zip"]);
                }
                #[cfg(target_os = "linux")]
                {
                    dialog = dialog.add_filter("Eclipse Linux tar.gz", &["gz", "tgz"]);
                }
                let Some(handle) = dialog.pick_file().await else {
                    return OfflineCompletion::Cancelled;
                };
                let path = handle.path().to_path_buf();
                let res = tokio::task::spawn_blocking(move || inspect_offline_archive(&path))
                    .await
                    .unwrap_or_else(|e| Err(anyhow!("校验线程异常：{e}")));
                OfflineCompletion::Inspected(res)
            }));
        }

        config_changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, rc: bool) -> Release {
        let asset = |name| Asset {
            name,
            state: "uploaded".into(),
            size: 100,
            digest: None,
        };
        Release {
            tag_name: tag.into(),
            draft,
            prerelease: rc,
            assets: vec![
                asset(format!("eclipse-windows-x64-{tag}.zip")),
                asset(format!("eclipse-linux-x86_64-{tag}.tar.gz")),
                asset("SHA256SUMS".into()),
            ],
        }
    }

    #[test]
    fn stable_versions_compare_numerically_and_prereleases_are_not_offered() {
        let local = Version::parse("0.25.2-rc.1").unwrap();
        let windows = Some(("windows-x64", "zip"));
        let offer = match newer(release("v0.25.2", false, false), &local, windows).unwrap() {
            CheckOutcome::Available(offer) => offer,
            CheckOutcome::Current { .. } => panic!("expected available update"),
        };
        match offer.payload.unwrap() {
            Payload::GitHub { archive, .. } => {
                assert_eq!(archive.name, "eclipse-windows-x64-v0.25.2.zip")
            }
            _ => panic!("expected GitHub payload"),
        }
        assert!(matches!(
            newer(release("v0.25.1", false, false), &local, windows).unwrap(),
            CheckOutcome::Current { latest_tag: Some(ref tag), .. } if tag == "v0.25.1"
        ));
        for (tag, draft, rc) in [
            ("v9.0.0", true, false),
            ("v0.25.3-rc1", false, true),
        ] {
            assert!(matches!(
                newer(release(tag, draft, rc), &local, windows).unwrap(),
                CheckOutcome::Current { latest_tag: None, .. }
            ));
        }
        let stable = Version::parse("0.25.9").unwrap();
        assert!(matches!(
            newer(release("v0.25.9", false, false), &stable, windows).unwrap(),
            CheckOutcome::Current { latest_tag: Some(ref tag), .. } if tag == "v0.25.9"
        ));
        assert!(matches!(
            newer(release("v0.25.10", false, false), &stable, windows).unwrap(),
            CheckOutcome::Available(_)
        ));
        assert!(newer(release("v9.9.9/foo", false, false), &local, windows).is_err());
    }

    #[test]
    fn requires_the_correct_platform_asset_and_unique_matching_checksum() {
        let mut release = release("v0.25.2", false, false);
        let a = release.assets[0].clone();
        release.assets.push(a.clone());
        let local = Version::parse("0.25.1").unwrap();
        let offer = match newer(release, &local, Some(("windows-x64", "zip"))).unwrap() {
            CheckOutcome::Available(offer) => offer,
            CheckOutcome::Current { .. } => panic!("expected available update"),
        };
        assert!(offer.payload.is_none());
        let sha = "a".repeat(64);
        let file = format!("{sha}  {}\n", a.name);
        assert_eq!(checksum(file.as_bytes(), &a.name).unwrap(), sha);
        assert!(checksum(file.repeat(2).as_bytes(), &a.name).is_err());
        assert!(checksum(file.as_bytes(), "another.zip").is_err());
        let mut a = a;
        a.digest = Some(format!("sha256:{}", "b".repeat(64)));
        assert!(expect_hash(&a, &sha).is_err());
    }

    #[test]
    fn fallback_only_notifies_for_a_canonical_github_stable_tag() {
        let correct =
            url::Url::parse("https://github.com/TheRainstorm/eclipse/releases/tag/v0.25.2")
                .unwrap();
        assert_eq!(release_tag(&correct), Some("v0.25.2"));
        for value in [
            "https://github.com/TheRainstorm/other/releases/tag/v0.25.2",
            "https://example.test/TheRainstorm/eclipse/releases/tag/v0.25.2",
            "https://github.com/TheRainstorm/eclipse/releases/tag/v0.25.2-rc1",
            "https://github.com/TheRainstorm/eclipse/releases/tag/v0.25.2/extra",
        ] {
            assert_eq!(release_tag(&url::Url::parse(value).unwrap()), None);
        }
    }

    #[test]
    fn mirror_sums_offer_parses_stable_release_and_rejects_bad_entries() {
        let sha_win = "1".repeat(64);
        let sha_lin = "2".repeat(64);
        let sums = format!(
            "{sha_win}  eclipse-windows-x64-v0.25.12.zip\n{sha_lin}  eclipse-linux-x86_64-v0.25.12.tar.gz\n"
        );
        let route = DownloadRoute::GitHubProxy {
            label: "ghfast.top".into(),
            prefix: "https://ghfast.top/".into(),
        };
        let offer = match offer_from_sums(
            sums.as_bytes(),
            &Version::parse("0.25.11-rc1").unwrap(),
            Some(("windows-x64", "zip")),
            route.clone(),
        )
        .unwrap()
        {
            CheckOutcome::Available(offer) => offer,
            CheckOutcome::Current { .. } => panic!("expected available update"),
        };
        assert_eq!(offer.tag, "v0.25.12");
        assert_eq!(offer.source_label, "ghfast.top");
        match offer.payload.unwrap() {
            Payload::Mirror {
                archive_name,
                archive_sha256,
                ..
            } => {
                assert_eq!(archive_name, "eclipse-windows-x64-v0.25.12.zip");
                assert_eq!(archive_sha256, sha_win);
            }
            _ => panic!("expected Mirror payload"),
        }
        // Same version returns Current while preserving the latest tag and mirror label.
        assert!(matches!(
            offer_from_sums(
                sums.as_bytes(),
                &Version::parse("0.25.12").unwrap(),
                Some(("windows-x64", "zip")),
                route.clone(),
            )
            .unwrap(),
            CheckOutcome::Current {
                latest_tag: Some(ref tag),
                ref source_label,
            } if tag == "v0.25.12" && source_label == "ghfast.top"
        ));
        // Prerelease is rejected
        let pre = format!("{sha_win}  eclipse-windows-x64-v0.25.13-rc1.zip\n");
        assert!(offer_from_sums(
            pre.as_bytes(),
            &Version::parse("0.25.12").unwrap(),
            Some(("windows-x64", "zip")),
            route,
        )
        .is_err());
    }

    #[test]
    fn custom_mirror_normalization_requires_clean_https() {
        assert_eq!(
            normalize_mirror_base("https://ghfast.top").unwrap(),
            "https://ghfast.top/"
        );
        assert_eq!(
            normalize_mirror_base("https://dl.example.com/eclipse/").unwrap(),
            "https://dl.example.com/eclipse/"
        );
        assert!(normalize_mirror_base("http://insecure.example.com/").is_err());
        assert!(normalize_mirror_base("https://user:pass@example.com/").is_err());
        assert!(normalize_mirror_base("https://example.com/?q=1").is_err());
        let routes = custom_mirror_routes("https://dl.example.com/eclipse").unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(
            routes[0].latest_sums_url(),
            "https://dl.example.com/eclipse/https://github.com/TheRainstorm/eclipse/releases/latest/download/SHA256SUMS"
        );
        assert_eq!(
            routes[1].latest_sums_url(),
            "https://dl.example.com/eclipse/SHA256SUMS"
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn only_the_current_packaged_linux_prefix_can_install_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("exact prefix");
        let base = root.join("opt/eclipse");
        let sha = "a".repeat(40);
        let release = base.join("releases").join(&sha[..12]);
        fs::create_dir_all(&release).unwrap();
        fs::write(
            release.join("version.json"),
            serde_json::json!({
                "source_commit":sha, "target":"x86_64-unknown-linux-gnu","format_version":4,
            })
            .to_string(),
        )
        .unwrap();
        let exe = release.join("eclipse");
        std::os::unix::fs::symlink(&release, base.join("current")).unwrap();
        assert_eq!(installation(&exe, &sha).unwrap().destination, root);
        assert!(installation(&exe, &"b".repeat(40)).is_err());
        fs::remove_file(base.join("current")).unwrap();
        assert!(installation(&exe, &sha).is_err());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn offline_linux_archive_inspection_verifies_checksums_and_rejects_tampering() {
        use std::process::Command;
        let temp = tempfile::tempdir().unwrap();
        let commit = "c".repeat(40);
        let pkg_dir = temp.path().join("eclipse-linux-x86_64-v0.25.12");
        fs::create_dir_all(&pkg_dir).unwrap();
        let eclipse_bytes = b"fake-eclipse-binary";
        let install_bytes = b"print('ok')\n";
        fs::write(pkg_dir.join("eclipse"), eclipse_bytes).unwrap();
        fs::write(pkg_dir.join("install.py"), install_bytes).unwrap();
        let eclipse_sha = format!("{:x}", Sha256::digest(eclipse_bytes));
        let install_sha = format!("{:x}", Sha256::digest(install_bytes));
        let manifest = serde_json::json!({
            "format_version": 4,
            "target": "x86_64-unknown-linux-gnu",
            "source_commit": commit,
            "client_version": "0.25.12",
            "service_version": "0.25.12",
            "built_at_utc": "2026-12-23T07:00:00Z",
            "sha256": {
                "eclipse": eclipse_sha,
                "install.py": install_sha,
            }
        });
        fs::write(pkg_dir.join("version.json"), manifest.to_string()).unwrap();

        let archive = temp.path().join("eclipse-linux-x86_64-v0.25.12 (1).tar.gz");
        let status = Command::new("tar")
            .args([
                "-czf",
                archive.to_str().unwrap(),
                "-C",
                temp.path().to_str().unwrap(),
                "eclipse-linux-x86_64-v0.25.12",
            ])
            .status()
            .unwrap();
        assert!(status.success());

        let inspected = inspect_offline_archive(&archive).unwrap();
        assert_eq!(inspected.info.client_version, "0.25.12");
        assert_eq!(inspected.info.source_commit, commit);
        assert_eq!(inspected.info.file_count, 2);

        // Tamper with a file inside the archive and ensure inspection rejects it.
        fs::write(pkg_dir.join("eclipse"), b"tampered-binary").unwrap();
        let bad_archive = temp.path().join("tampered.tar.gz");
        let status = Command::new("tar")
            .args([
                "-czf",
                bad_archive.to_str().unwrap(),
                "-C",
                temp.path().to_str().unwrap(),
                "eclipse-linux-x86_64-v0.25.12",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        assert!(inspect_offline_archive(&bad_archive).is_err());
    }
}

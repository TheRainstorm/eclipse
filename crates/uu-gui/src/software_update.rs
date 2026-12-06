//! The launcher checks one public stable channel. Installation is local and
//! explicit, using the same package installers as a manual complete upgrade.
use anyhow::{anyhow, ensure, Context, Result};
use eframe::egui;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

const API: &str = "https://api.github.com/repos/TheRainstorm/eclipse";
const REPOSITORY: &str = crate::brand::REPOSITORY;
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const CHECK_RETRY: Duration = Duration::from_secs(30 * 60);
const META_LIMIT: usize = 256 * 1024;
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;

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
struct Offer {
    tag: String,
    payload: Option<(Asset, Asset)>,
    in_app: bool,
}

impl Offer {
    fn release_url(&self) -> String {
        format!("{REPOSITORY}/releases/tag/{}", self.tag)
    }

    fn download_url(&self, asset: &Asset) -> String {
        format!("{REPOSITORY}/releases/download/{}/{}", self.tag, asset.name)
    }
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
) -> Result<Option<Offer>> {
    if release.draft || release.prerelease {
        return Ok(None);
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
        return Ok(None);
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
        Some((
            get(&format!("eclipse-{kind}-{tag}.{extension}"), MAX_ARCHIVE)?,
            get("SHA256SUMS", META_LIMIT as u64)?,
        ))
    });
    Ok(Some(Offer {
        tag,
        payload,
        in_app: false,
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
        .connect_timeout(Duration::from_secs(7))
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

async fn metadata(request: reqwest::RequestBuilder, limit: usize) -> Result<Vec<u8>> {
    let mut response = request
        .timeout(Duration::from_secs(18))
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

async fn download(
    client: &reqwest::Client,
    offer: &Offer,
    asset: &Asset,
    expected: &str,
    path: &Path,
) -> Result<()> {
    let mut response = client
        .get(offer.download_url(asset))
        .timeout(Duration::from_secs(600))
        .send()
        .await?
        .error_for_status()?;
    ensure!(
        response.content_length().is_none_or(|n| n == asset.size),
        "Release download size differs"
    );
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut sha = Sha256::new();
    let mut received = 0;
    while let Some(part) = response.chunk().await? {
        received += part.len() as u64;
        ensure!(received <= asset.size, "Release download is too large");
        file.write_all(&part)?;
        sha.update(part);
    }
    ensure!(received == asset.size, "Incomplete release download");
    let actual = format!("{:x}", sha.finalize());
    ensure!(
        actual == expected,
        "Release archive SHA-256 differs from SHA256SUMS"
    );
    expect_hash(asset, &actual)?;
    file.sync_all()?;
    Ok(())
}

#[derive(Deserialize)]
struct Package {
    source_commit: String,
    format_version: u8,
    target: String,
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
                && release
                    .file_name()
                    .is_some_and(|n| n.to_str().is_some_and(|n| n == &running[..12]
                        || n.starts_with(&format!("{}-plugins-", &running[..12]))))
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

async fn check() -> Result<Option<Offer>> {
    let client = github()?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let api = async {
        let response = metadata(request(&client, "releases/latest"), META_LIMIT).await?;
        newer(
            serde_json::from_slice(&response)?,
            &current,
            platform().map(|(p, e, _, _)| (p, e)),
        )
    }
    .await;
    let mut update = match api {
        Ok(offer) => offer,
        Err(api_error) => {
            // Public API requests can be limited per shared IP. GitHub's
            // stable release pointer is enough to notify, never to install.
            let fallback = client
                .head(format!("{REPOSITORY}/releases/latest"))
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status);
            match fallback
                .ok()
                .and_then(|response| release_tag(response.url()).map(str::to_owned))
            {
                Some(tag_name) => newer(
                    Release {
                        tag_name,
                        draft: false,
                        prerelease: false,
                        assets: vec![],
                    },
                    &current,
                    None,
                )?,
                None => return Err(api_error),
            }
        }
    };
    if let Some(offer) = &mut update {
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

fn apply(install: &Installation, archive: &Path, revision: &str) -> Result<()> {
    use std::process::Command;
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new("python3");
        command
            .args(["-I", "-c", include_str!("software_update/linux.py")])
            .arg(archive)
            .arg(&install.destination)
            .arg(revision);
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
            .env("ECLIPSE_UPDATE_ARCHIVE", archive)
            .env("ECLIPSE_UPDATE_DESTINATION", &install.destination)
            .env("ECLIPSE_UPDATE_REVISION", revision);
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
    ensure!(
        package(&install.manifest)?.source_commit == revision,
        "Installer did not activate the verified release"
    );
    Ok(())
}

async fn install(offer: Offer) -> Result<()> {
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
    let (asset, sums) = offer
        .payload
        .as_ref()
        .context("No matching verified package for this platform")?;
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
    let bytes = metadata(client.get(offer.download_url(sums)), META_LIMIT).await?;
    ensure!(
        bytes.len() as u64 == sums.size,
        "Release checksum list size differs"
    );
    expect_hash(sums, &format!("{:x}", Sha256::digest(&bytes)))?;
    let expected = checksum(&bytes, &asset.name)?;
    let stage = tempfile::Builder::new()
        .prefix("eclipse-update-")
        .tempdir()?;
    let archive = stage.path().join(&asset.name);
    download(&client, &offer, asset, &expected, &archive).await?;
    let latest = current_installation()?;
    ensure!(
        initial.manifest == latest.manifest && initial.destination == latest.destination,
        "The update destination changed"
    );
    apply(&latest, &archive, &commit.sha)
}

#[derive(Default)]
pub(super) struct Updates {
    state: State,
    next: Option<Instant>,
    job: Option<mpsc::Receiver<Completion>>,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Checking,
    Current,
    Available(Offer),
    Installing,
    Installed(String),
    CheckError(String),
    InstallError(Offer, String),
}

enum Completion {
    Checked(Result<Option<Offer>>),
    Installed(Offer, Result<()>),
}

fn background(
    ctx: &egui::Context,
    task: impl std::future::Future<Output = Completion> + Send + 'static,
) -> mpsc::Receiver<Completion> {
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

impl Updates {
    pub fn version(&self) -> Option<&str> {
        match &self.state {
            State::Available(offer) | State::InstallError(offer, _) => Some(&offer.tag),
            _ => None,
        }
    }

    fn start_check(&mut self, ctx: &egui::Context) {
        self.state = State::Checking;
        self.job = Some(background(ctx, async {
            Completion::Checked(check().await)
        }));
    }

    #[cfg(windows)]
    pub(super) fn installing(&self) -> bool { matches!(self.state, State::Installing) }

    pub fn tick(&mut self, ctx: &egui::Context) {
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
                        Ok(Some(offer)) => State::Available(offer),
                        Ok(None) => State::Current,
                        Err(error) => State::CheckError(error.to_string()),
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
            self.start_check(ctx);
        } else {
            ctx.request_repaint_after(next.saturating_duration_since(now));
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        use uu_i18n::text;
        ui.separator();
        ui.strong(text("软件更新"));
        let mut selected = None;
        match &self.state {
            State::Idle => {
                ui.weak(text("启动后会自动检查 GitHub 正式版本。"));
            }
            State::Checking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(text("正在检查更新…"));
                });
            }
            State::Current => {
                ui.label(text("没有比当前版本更新的正式版本。"));
            }
            State::Available(offer) | State::InstallError(offer, _) => {
                ui.label(uu_i18n::format!("有新版本 {}", &offer.tag));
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
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(text("正在下载、校验并安装更新…"));
                });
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
                ui.collapsing(text("诊断详情"), |ui| {
                    ui.label(error);
                });
            }
        }
        if let Some(offer) = selected {
            self.state = State::Installing;
            self.job = Some(background(ui.ctx(), async {
                let result = install(offer.clone()).await;
                Completion::Installed(offer, result)
            }));
        } else if self.job.is_none()
            && !matches!(self.state, State::Installed(_))
            && ui
                .add(crate::theme::secondary_button(text("检查更新")))
                .clicked()
        {
            self.start_check(ui.ctx());
        }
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
        let offer = newer(release("v0.25.2", false, false), &local, windows)
            .unwrap()
            .unwrap();
        assert_eq!(
            offer.payload.unwrap().0.name,
            "eclipse-windows-x64-v0.25.2.zip"
        );
        for (tag, draft, rc) in [
            ("v0.25.1", false, false),
            ("v9.0.0", true, false),
            ("v0.25.3-rc1", false, true),
        ] {
            assert!(newer(release(tag, draft, rc), &local, windows)
                .unwrap()
                .is_none());
        }
        let stable = Version::parse("0.25.9").unwrap();
        assert!(newer(release("v0.25.9", false, false), &stable, windows)
            .unwrap()
            .is_none());
        assert!(newer(release("v0.25.10", false, false), &stable, windows)
            .unwrap()
            .is_some());
        assert!(newer(release("v9.9.9/foo", false, false), &local, windows).is_err());
    }

    #[test]
    fn requires_the_correct_platform_asset_and_unique_matching_checksum() {
        let mut release = release("v0.25.2", false, false);
        let a = release.assets[0].clone();
        release.assets.push(a.clone());
        let local = Version::parse("0.25.1").unwrap();
        let offer = newer(release, &local, Some(("windows-x64", "zip")))
            .unwrap()
            .unwrap();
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
}

//! User preferences are separate from credentials and installation files.
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub use uu_core::client_settings::{ClientSettings, CodecPreference, CursorMode};

pub(super) fn displayed_bitrate_preset(index:usize, native:bool)->usize {
    match (index,native) {
        (0,true)=>5,
        (5,false)=>0,
        _=>index,
    }
}
pub(super) fn bitrate_label(index:usize,native:bool)->&'static str {
    uu_i18n::text(super::BITRATE_PRESETS[displayed_bitrate_preset(index,native)])
}
pub(super) fn recommended_bitrate(settings:&ClientSettings,actual_size:Option<[u32;2]>,actual_codec:Option<&str>)->Option<u32> {
    use uu_core::native::VideoCodec;
    let [width,height]=actual_size.filter(|s|s[0]>0&&s[1]>0).or(settings.native_request().bounds)?;
    let codec=match settings.codec {
        CodecPreference::H264=>VideoCodec::H264,CodecPreference::Hevc=>VideoCodec::Hevc,
        CodecPreference::Av1=>VideoCodec::Av1,CodecPreference::Pyrowave=>VideoCodec::Pyrowave,
        CodecPreference::Auto=>match actual_codec?.rsplit('/').next()?.to_ascii_lowercase().as_str() {
            "h264"=>VideoCodec::H264,"h265"|"hevc"=>VideoCodec::Hevc,"av1"=>VideoCodec::Av1,"pyrowave"=>VideoCodec::Pyrowave,_=>return None,
        },
    };
    Some(uu_core::bitrate::recommended_kbps(width,height,settings.fps,codec))
}

fn save_profile_client_settings(store:&uu_core::device_book::Store,connection:&super::sessions::ConnectionTarget,settings:ClientSettings)->anyhow::Result<()> {
    let id=match connection.base() {
        super::sessions::ConnectionTarget::NativeProfile{id,..}=>id,
        _=>anyhow::bail!("{}",uu_i18n::format!("当前串流没有可编辑的设备配置")),
    };
    let book=store.read()?;
    let profile=book.device(id)?;
    if let Some(target)=connection.display_client_key() {
        return store.save_display_client_settings(&profile.id,&target,settings);
    }
    // The base profile owns presets even when this view has a temporary
    // virtual-display intent. Use the preset API: save_device preserves the
    // stored presets to protect them from stale device-editor snapshots.
    if let Some(mut config)=profile.selected_client.as_ref()
        .and_then(|selected|profile.client_configs.iter().find(|config|&config.id==selected)).cloned() {
        config.settings=settings;
        store.save_client_config(&profile.id,config)
    } else {
        store.save_and_select_client_config(&profile.id,uu_core::client_settings::NamedClientSettings::new(uu_i18n::text("串流设置"),settings))
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeviceView { #[default] Cards, List }
pub(super) const DEVICE_ICON_RANGE: std::ops::RangeInclusive<f32> = 80.0..=480.0;
pub(super) const DEVICE_TEXT_RANGE: std::ops::RangeInclusive<f32> = 10.0..=36.0;

pub(super) const PHOTOGRAPHY_WALLPAPER: &str = "https://picsum.photos/1920/1080";

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WallpaperSource { #[default] Photography, Bing, #[serde(alias="anime",alias="wallhaven")] Plugin, CustomApi, Favorites }

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all="snake_case")]
pub enum WallpaperRefresh { Never, OnOpen, #[default] EveryHours }
impl WallpaperRefresh {
    pub const ALL:[Self;3]=[Self::Never,Self::OnOpen,Self::EveryHours];
    pub fn label(self)->&'static str {uu_i18n::text(match self {Self::Never=>"不刷新",Self::OnOpen=>"每次打开",Self::EveryHours=>"每 X 小时"})}
}
impl WallpaperSource {
    pub const ALL: [Self; 4] = [Self::Bing, Self::Photography, Self::CustomApi, Self::Favorites];
    pub fn label(self) -> &'static str {
        uu_i18n::text(match self {
            Self::Bing=>"必应每日壁纸", Self::Photography => "摄影", Self::Plugin => "插件", Self::CustomApi => "自定义 API", Self::Favorites => "收藏",
        })
    }
    fn legacy(api: &str) -> Self {
        match api.trim().trim_end_matches('/') {
            PHOTOGRAPHY_WALLPAPER => Self::Photography,
            _ => Self::CustomApi,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    #[serde(flatten)]
    pub client: ClientSettings,
    /// Global application bindings. Legacy files migrate from the global client
    /// defaults; per-device/profile bindings no longer override application keys.
    pub application_hotkeys: Option<uu_core::hotkeys::Bindings>,
    /// Software appearance is global, never part of a device's client profile.
    #[serde(with = "super::theme::PreferenceStorage")]
    pub theme_preference: egui::ThemePreference,
    /// Global color family; device profiles never override it.
    pub color_theme: super::theme::ColorTheme,
    pub language: uu_i18n::Language,
    pub onboarding_dismissed: bool,
    pub lan_discovery: bool,
    // Retained only to migrate older configurations into connection services.
    pub lan_service_port: u16,
    pub lan_discovery_port: u16,
    pub device_view: DeviceView,
    pub devices_hidden: bool,
    pub device_icon_size: f32,
    pub device_text_size: f32,
    pub wallpaper_enabled: bool,
    pub wallpaper_refresh: WallpaperRefresh,
    pub wallpaper_refresh_hours: u32,
    #[serde(default)]
    pub app_autostart:bool,
    /// Missing values inherit the previous foreground-host preference once.
    #[serde(default)]
    pub start_service_on_open:Option<bool>,
    #[serde(default)]
    pub close_to_tray:bool,
    pub virtual_display_presets: super::virtual_display_presets::Presets,
    #[serde(default)]
    pub wallpaper_source: WallpaperSource,
    #[serde(default)]
    pub wallpaper_plugin: Option<super::wallpaper_plugins::Selection>,
    pub wallpaper_favorite: Option<String>,
    /// Retained while built-in sources are selected, so returning to Custom API
    /// restores the user's own URL.
    #[serde(default="legacy_wallpaper_api")]
    pub wallpaper_api: String,
}
fn legacy_wallpaper_api()->String {PHOTOGRAPHY_WALLPAPER.into()}
impl Default for Settings {
    fn default() -> Self {
        Self { client: ClientSettings::default(), application_hotkeys:None, theme_preference:super::theme::DEFAULT_PREFERENCE, color_theme:Default::default(), language:uu_i18n::Language::default(), onboarding_dismissed:false,lan_discovery:true,
            lan_service_port:uu_core::native_discovery::SERVICE_PORT,
            lan_discovery_port:uu_core::native_discovery::DISCOVERY_PORT,
            device_view:DeviceView::Cards, devices_hidden:false, device_icon_size:230.0, device_text_size:17.0, wallpaper_enabled:true, app_autostart:false,start_service_on_open:Some(true),close_to_tray:true,virtual_display_presets:Default::default(),
            wallpaper_source:WallpaperSource::Photography, wallpaper_refresh:WallpaperRefresh::EveryHours,wallpaper_refresh_hours:24,wallpaper_plugin:None,wallpaper_favorite:None, wallpaper_api:PHOTOGRAPHY_WALLPAPER.into() }
    }
}
impl std::ops::Deref for Settings {
    type Target = ClientSettings;
    fn deref(&self) -> &Self::Target { &self.client }
}
impl std::ops::DerefMut for Settings {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.client }
}
impl Settings {
    pub(super) fn dismiss_onboarding(path: &Path) -> anyhow::Result<()> {
        let mut latest = Self::load(path)?;
        latest.onboarding_dismissed = true;
        latest.save(path)
    }
    pub fn wallpaper_url(&self) -> &str {
        match self.wallpaper_source {
            WallpaperSource::Bing => "bing://daily/zh-CN",
            WallpaperSource::Photography => PHOTOGRAPHY_WALLPAPER,
            WallpaperSource::Plugin => "plugin",
            WallpaperSource::CustomApi => self.wallpaper_api.trim(),
            WallpaperSource::Favorites => "favorites",
        }
    }
    pub fn wallpaper_identity(&self)->String {
        match self.wallpaper_source {
            WallpaperSource::Favorites=>format!("favorites:{}",self.wallpaper_favorite.as_deref().unwrap_or_default()),
            WallpaperSource::Plugin=>self.wallpaper_plugin.as_ref().map(|source|source.identity()).unwrap_or_else(||"plugin://unavailable".into()),
            _=>self.wallpaper_url().into(),
        }
    }
    pub fn application_hotkeys(&self)->&uu_core::hotkeys::Bindings {
        self.application_hotkeys.as_ref().unwrap_or(&self.client.hotkeys)
    }
    fn use_application_hotkeys(&mut self) {
        if let Some(keys)=&self.application_hotkeys {self.client.hotkeys=keys.clone();}
    }
    fn validate(&self)->anyhow::Result<()> {
        self.client.validate()?;
        anyhow::ensure!(DEVICE_ICON_RANGE.contains(&self.device_icon_size) && DEVICE_TEXT_RANGE.contains(&self.device_text_size), "invalid device appearance size");
        anyhow::ensure!((1..=8760).contains(&self.wallpaper_refresh_hours),"invalid wallpaper refresh interval");
        self.virtual_display_presets.validate()?;
        anyhow::ensure!(self.application_hotkeys().issues().is_empty(),"{}", uu_i18n::format!("客户端快捷键存在冲突，请在应用设置中修正"));
        anyhow::ensure!(self.lan_service_port>0&&self.lan_discovery_port>0,"{}", uu_i18n::format!("局域网端口必须在 1–65535 之间"));
        if self.wallpaper_enabled && self.wallpaper_source == WallpaperSource::CustomApi {
            anyhow::ensure!(self.wallpaper_api.len()<=2048,"{}", uu_i18n::format!("壁纸接口地址过长"));
            let url=reqwest::Url::parse(self.wallpaper_url()).map_err(|_|anyhow::anyhow!("{}", uu_i18n::format!("请输入有效的壁纸图片 URL")))?;
            anyhow::ensure!(matches!(url.scheme(),"http"|"https")&&url.host_str().is_some()&&url.username().is_empty()&&url.password().is_none(),"{}", uu_i18n::format!("壁纸接口须为不含登录凭据的 HTTP / HTTPS 图片地址"));
        }
        if let Some(source)=&self.wallpaper_plugin {source.validate()?;}
        Ok(())
    }
    fn capture_values(&self)->((u32,bool,bool,bool),(usize,u32,usize,[u32;2]),bool,CodecPreference,bool,bool,u32) {
        ((self.fps,self.follow_remote_fps,self.follow_local_fps,self.limit_fps_to_local),
            (self.bitrate,if self.bitrate==4{self.custom_mbps}else{0},self.resolution,self.custom_resolution),
            self.cursor_mode.remote(),self.codec,self.hevc_preferred(),self.hdr,self.network_budget_mbps)
    }
    pub fn path() -> Option<PathBuf> {
        uu_core::Config::from_env()
            .ok()
            .map(|c| c.at("gui-settings.yaml"))
    }
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        Ok(uu_core::config_file::read_with(path, 64 * 1024, Self::decode)?.unwrap_or_default())
    }
    fn decode(format: uu_core::config_file::Format, bytes: &[u8]) -> anyhow::Result<Self> {
        // Decode the domain object directly to reject duplicate fields. Inspect
        // the original keys separately only for legacy wallpaper migrations.
        let mut s: Self = format.decode(bytes)
            .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("设置文件格式无效；原文件已保留，未自动覆盖")))?;
        let stored: serde_json::Value = format.decode(bytes)?;
        if s.wallpaper_plugin.is_none() {
            if let Some(source @ ("anime" | "wallhaven"))=stored.get("wallpaper_source").and_then(serde_json::Value::as_str) {
                s.wallpaper_plugin=Some(super::wallpaper_plugins::Selection{plugin:source.into(),source:source.into()});
            }
        }
        if s.wallpaper_plugin.as_ref().is_some_and(|v|v.plugin=="wallpaper-bing") {
            if s.wallpaper_source==WallpaperSource::Plugin {s.wallpaper_source=WallpaperSource::Bing;}
            s.wallpaper_plugin=None;
        } else if let Some(selection)=&mut s.wallpaper_plugin {
            if matches!(selection.plugin.as_str(),"wallpapers"|"anime"|"wallhaven"|"wallpaper-pipw"|"wallpaper-wallhaven") {
                selection.plugin="wallpaper-collects".into();
            }
        }
        // Legacy files only recorded a URL. Infer once on read, without writing
        // the original file or replacing an explicitly chosen source.
        if stored.get("wallpaper_source").is_none() {
            s.wallpaper_source = WallpaperSource::legacy(&s.wallpaper_api);
        }
        // These two legacy fields only seed first migration into services.
        if s.lan_service_port==47998 { s.lan_service_port=uu_core::native_discovery::SERVICE_PORT; }
        if s.lan_discovery_port==47999 { s.lan_discovery_port=uu_core::native_discovery::DISCOVERY_PORT; }
        s.fps = s.fps.clamp(5, 240);
        s.bitrate = s.bitrate.min(6);
        s.custom_mbps = s.custom_mbps.clamp(1, 1000);
        s.resolution = s.resolution.min(uu_core::client_settings::CUSTOM_RESOLUTION);
        s.volume = s.volume.min(100);
        anyhow::ensure!(s.lan_service_port != 0 && s.lan_discovery_port != 0,
            "{}", uu_i18n::format!("局域网端口必须在 1–65535 之间；原文件已保留"));
        s.validate()?;
        Ok(s)
    }
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        self.validate()?;
        anyhow::ensure!(self.lan_service_port != 0 && self.lan_discovery_port != 0,
            "{}", uu_i18n::format!("局域网端口必须在 1–65535 之间"));
        // Automatic HUD/audio changes must not overwrite a broken original.
        // Recheck on every write, including after a second window changes it.
        let latest = Self::load(path)?;
        let mut merged = self.clone();
        merged.onboarding_dismissed |= latest.onboarding_dismissed;
        save_yaml(&merged, path)
    }

    /// A profile edit changes only client defaults, preserving newer software settings and shortcuts.
    pub(super) fn save_client(&self, path: &Path) -> anyhow::Result<()> {
        let mut latest = Self::load(path)?;
        let hotkeys=latest.application_hotkeys().clone();
        latest.client = self.client.clone();
        latest.client.hotkeys=hotkeys;
        latest.save(path)
    }

    /// Only called by the user's explicit recovery action in Settings.
    pub fn backup_and_save(&self, path: &Path) -> anyhow::Result<Option<PathBuf>> {
        self.validate()?;
        if Self::load(path).is_ok() {
            self.save(path)?;
            return Ok(None);
        }
        // A failed first migration leaves only the legacy JSON. Back up the
        // actual unreadable configuration before creating its replacement.
        let source = if path.try_exists()? { path.to_owned() } else { path.with_extension("json") };
        let original = read_bounded(&source, 1024 * 1024)
            .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("无法安全备份异常设置；请先修复文件或读取权限后重试")))?;
        let backup = path.with_file_name(format!("gui-settings.backup-{}.{}", uuid::Uuid::new_v4(), source.extension().and_then(|s|s.to_str()).unwrap_or("yaml")));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&backup)?;
        if let Err(error) = file.write_all(&original).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&backup);
            return Err(error.into());
        }
        drop(file);
        anyhow::ensure!(read_bounded(&source, 1024 * 1024)? == original && (source == path || !path.try_exists()?),
            "{}", uu_i18n::format!("设置在备份期间发生变化，已保留备份；请重新读取后重试"));
        save_yaml(self, path).map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("异常设置已备份，但新设置保存失败；请检查目录写权限")))?;
        Ok(Some(backup))
    }
}

pub(super) fn read_bounded(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "settings size limit exceeded"));
    }
    Ok(bytes)
}

pub(super) fn save_yaml(value: &impl Serialize, path: &Path) -> anyhow::Result<()> {
    let bytes = uu_core::config_file::encode(value)?;
    anyhow::ensure!(bytes.len() <= 64 * 1024, "configuration exceeds 64 KiB");
    save_bytes(path, &bytes)
}

pub(super) fn save_json(value: &impl Serialize, path: &Path) -> anyhow::Result<()> {
    save_bytes(path,&serde_json::to_vec_pretty(value)?)
}
pub(super) fn save_bytes(path:&Path,bytes:&[u8])->anyhow::Result<()> {
    std::fs::create_dir_all(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("设置目录无效")))?,
    )?;
    let temp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let result = (|| -> anyhow::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)] {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // std also supports Windows replacement while another window still
        // has the old file open, via its POSIX-rename fallback.
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

/// File reads stay off the rendering thread. One bounded mailbox per window
/// carries the newest global settings; dropping the owner wakes the worker.
#[derive(Default)]
pub(super) struct ApplicationWatch {
    worker:Option<ApplicationWorker>,
}
struct ApplicationWorker {
    stopped:std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread:std::thread::JoinHandle<()>,
    values:std::sync::mpsc::Receiver<Settings>,
}
impl Drop for ApplicationWorker {
    fn drop(&mut self) {
        self.stopped.store(true,std::sync::atomic::Ordering::Release);
        self.thread.thread().unpark();
        // Filesystem completion owns the remaining cleanup; never join on UI.
    }
}
impl ApplicationWatch {
    pub(super) fn changed(&mut self,path:&Path)->Option<Settings> {
        if self.worker.is_none() {
            let path=path.to_owned();let stopped=std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));let stop=stopped.clone();
            let (tx,values)=std::sync::mpsc::sync_channel(1);
            let thread=std::thread::spawn(move||{
                let mut modified=None;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    if let Some(at)=std::fs::metadata(&path).ok().and_then(|m|m.modified().ok()).filter(|at|Some(*at)!=modified) {
                        if let Ok(settings)=Settings::load(&path) {
                            match tx.try_send(settings) {
                                Ok(())=>modified=Some(at),
                                Err(std::sync::mpsc::TrySendError::Disconnected(_))=>break,
                                Err(std::sync::mpsc::TrySendError::Full(_))=>{},
                            }
                        }
                    }
                    if !stop.load(std::sync::atomic::Ordering::Acquire){std::thread::park_timeout(std::time::Duration::from_millis(750));}
                }
            });
            self.worker=Some(ApplicationWorker{stopped,thread,values});
        }
        self.worker.as_ref()?.values.try_recv().ok()
    }
}

impl super::App {
    /// Menus, hotkeys and Save/Apply share the same viewport request and draft.
    /// Persistence remains owned by the caller's existing settings transaction.
    pub(super) fn set_presentation_vsync(&mut self,ctx:&egui::Context,enabled:bool) {
        self.preferences.vsync=enabled;
        self.settings_draft.vsync=enabled;
        eframe::request_vsync(ctx,enabled);
    }

    pub(super) fn poll_application_settings(&mut self) {
        let Some(path)=Settings::path() else{return;};
        if let Some(value)=self.application_settings_watch.changed(&path) {
            if self.preferences.theme_preference != value.theme_preference || self.preferences.color_theme != value.color_theme {
                // Preserve independently edited mode/color drafts. Only the
                // applied appearance follows the newest global file snapshot.
                if self.settings_draft.theme_preference == self.preferences.theme_preference {
                    self.settings_draft.theme_preference = value.theme_preference;
                }
                if self.settings_draft.color_theme == self.preferences.color_theme {
                    self.settings_draft.color_theme = value.color_theme;
                }
                self.preferences.theme_preference = value.theme_preference;
                self.preferences.color_theme = value.color_theme;
                super::theme::apply_appearance(&self.context, value.theme_preference, value.color_theme);
                self.hud_cache.invalidate();
                self.context.request_repaint();
            }
            // Main and management contexts follow the same global appearance;
            // the remaining compatibility/client fields keep their stream scope.
            if self.stream_target.is_none(){return;}
            let keys=value.application_hotkeys().clone();
            if self.preferences.hotkeys!=keys {
                self.recover_input("application_hotkeys_changed");
                self.preferences.hotkeys=keys.clone();self.settings_draft.hotkeys=keys;
            }
            self.preferences.application_hotkeys=value.application_hotkeys;
            if self.preferences.virtual_display_presets!=value.virtual_display_presets {
                self.preferences.virtual_display_presets=value.virtual_display_presets.clone();
                self.settings_draft.virtual_display_presets=value.virtual_display_presets;
                self.context.request_repaint();
            }
            if self.preferences.language!=value.language {
                self.preferences.language=value.language;self.settings_draft.language=value.language;
                uu_i18n::set_language(value.language);self.hud_cache.invalidate();self.context.request_repaint();
            }
        }
    }

    pub(super) fn set_settings_notice(&mut self, text: impl Into<String>) {
        self.settings_notice = text.into();
        self.settings_notice_at = Some(std::time::Instant::now());
    }

    fn expire_settings_notice(&mut self, ctx: &egui::Context) {
        if !self.settings_notice.is_empty()
            && !self.settings_storage_error
            && !super::ui_feedback::looks_like_error(&self.settings_notice)
            && self
                .settings_notice_at
                .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(2))
        {
            self.settings_notice.clear();
            self.settings_notice_at = None;
        } else if self.settings_notice_at.is_some()
            && !super::ui_feedback::looks_like_error(&self.settings_notice)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    pub(super) fn prepare_home_settings(&mut self) {
        self.snapshot_preferences();
        self.settings_draft = self.preferences.clone();
        self.storage.discard();
        self.about_open = false;
        self.native_ui.open = false;
        self.native_host.open = false;
        self.lan.host.open = false;
        self.displays.menu_open = false;
        self.stream_menu.open = false;
        self.context.memory_mut(|memory| memory.close_popup());
        self.context.request_repaint();
    }

    pub(super) fn discard_home_settings(&mut self) {
        self.settings_draft = self.preferences.clone();
        self.storage.discard();
        self.settings_notice.clear();
        self.settings_notice_at = None;
    }

    pub(super) fn settings_home(&mut self, ctx: &egui::Context) {
        self.expire_settings_notice(ctx);
        let dirty = self.settings_draft != self.preferences || self.storage.dirty();
        let mut actions = super::settings_page::Actions::default();
        egui::SidePanel::left("home-settings-navigation")
            .exact_width(if ctx.screen_rect().width() < 720.0 { 156.0 } else { 190.0 })
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(super::theme::palette(&ctx.style().visuals).sidebar)
                    .inner_margin(egui::Margin::symmetric(14.0, 18.0)),
            )
            .show(ctx, |ui| {
                for section in super::settings_page::SoftwareSection::ALL {
                    let tab=super::workspace_ui::SettingsView::Software(section);
                    if ui
                        .add_sized(
                            [ui.available_width(), 40.0],
                            egui::SelectableLabel::new(self.workspace.route.settings == tab, section.label()),
                        )
                        .clicked()
                    {
                        self.workspace.route.settings = tab;
                    }
                    ui.add_space(4.0);
                }
                let plugins=super::workspace_ui::SettingsView::Plugins;
                if ui.add_sized([ui.available_width(),40.],egui::SelectableLabel::new(self.workspace.route.settings==plugins,uu_i18n::text("插件管理"))).clicked(){self.workspace.route.settings=plugins;}
                ui.separator();
                let about=super::workspace_ui::SettingsView::About;
                if ui.add_sized([ui.available_width(),40.],egui::SelectableLabel::new(self.workspace.route.settings==about,uu_i18n::text("关于"))).clicked(){self.workspace.route.settings=about;}
            });
        let view = self.workspace.route.settings;
        let mut plugin_actions=Vec::new();
        if matches!(view,super::workspace_ui::SettingsView::Software(_)) {
            egui::TopBottomPanel::bottom("home-settings-actions")
                .exact_height(if ctx.screen_rect().height() < 520.0 { 54.0 } else { 66.0 })
                .frame(
                    egui::Frame::none()
                        .fill(super::theme::palette(&ctx.style().visuals).card)
                        .inner_margin(egui::Margin::symmetric(20.0, 12.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal_centered(|ui| {
                        if ui.add_enabled(!self.storage.busy(),super::theme::secondary_button(uu_i18n::text("恢复默认"))).clicked() {
                            actions.reset = true;
                        }
                        if dirty {
                            ui.label(egui::RichText::new(uu_i18n::text("有未保存的更改")).size(12.0).color(super::theme::palette(ui.visuals()).muted));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.storage.busy(),
                                    super::theme::primary_button(self.storage.saving_label()),
                                )
                                .clicked()
                            {
                                actions.apply = true;
                            }
                            if ui.add_enabled(!self.storage.busy(),super::theme::ghost_button(uu_i18n::text("取消"))).clicked() {
                                actions.back = true;
                            }
                        });
                    });
                });
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(super::theme::palette(&ctx.style().visuals).base)
                    .inner_margin(if ctx.screen_rect().height() < 520.0 { 14.0 } else { 24.0 }),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("home-settings-content", view))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().min(860.0));
                        ui.heading(match view {
                            super::workspace_ui::SettingsView::Software(section) => section.label(),
                            super::workspace_ui::SettingsView::Plugins => uu_i18n::text("插件管理"),
                            super::workspace_ui::SettingsView::About => uu_i18n::text("关于 Eclipse"),
                        });
                        ui.add_space(12.0);
                        if !self.settings_notice.is_empty() {
                            let error = self.settings_storage_error
                                || super::ui_feedback::looks_like_error(&self.settings_notice);
                            ui.label(
                                egui::RichText::new(&self.settings_notice)
                                    .color(if error { super::theme::palette(ui.visuals()).danger } else { super::theme::palette(ui.visuals()).success }),
                            );
                            ui.add_space(10.0);
                        }
                        match view {
                            super::workspace_ui::SettingsView::Software(section) => {
                                super::settings_page::software(
                                    ui,
                                    &mut self.settings_draft,
                                    &mut actions,
                                    section,
                                    &self.plugins.wallpapers(),
                                );
                                if section == super::settings_page::SoftwareSection::General
                                    && self.stream_target.is_none() && self.workspace_tabs.is_none() {
                                    self.storage.show(ui);
                                }
                                if section == super::settings_page::SoftwareSection::Appearance {
                                    if self.background.favorites_editor(ui,&mut self.settings_draft) {
                                        // Clicking an image is an explicit wallpaper selection;
                                        // persist only these appearance fields, not other drafts.
                                        self.preferences.wallpaper_source=WallpaperSource::Favorites;
                                        self.preferences.wallpaper_favorite=self.settings_draft.wallpaper_favorite.clone();
                                        self.preferences.wallpaper_enabled=self.settings_draft.wallpaper_enabled;
                                        self.persist_preferences();
                                    }
                                }
                                if section == super::settings_page::SoftwareSection::Appearance
                                    && !self.background.notice.is_empty() {
                                    ui.add_space(8.0);
                                    self.background.notice.show(ui,super::ui_feedback::Scope::Wallpaper);
                                }
                            }
                            super::workspace_ui::SettingsView::About => {
                                self.about_content(ui);
                            }
                            super::workspace_ui::SettingsView::Plugins => plugin_actions=self.plugins.settings(ui),
                        }
                    });
            });
        self.plugin_actions(plugin_actions);
        if actions.tutorial {self.onboarding_open = true;}
        if actions.back {
            self.leave_settings();
        }
        if actions.reset {
            if let super::workspace_ui::SettingsView::Software(section)=view {
                section.reset(&mut self.settings_draft);
            }
        }
        if actions.previous_wallpaper && self.settings_draft.wallpaper_enabled{self.background.sync(&self.settings_draft,ctx);self.background.previous(ctx);}
        if actions.today_wallpaper && self.settings_draft.wallpaper_enabled{self.background.sync(&self.settings_draft,ctx);self.background.today(ctx);}
        if actions.next_wallpaper && self.settings_draft.wallpaper_enabled {
            self.background.sync(&self.settings_draft, ctx);
            self.background.next(ctx);
        }
        if actions.apply {
            let destination=match self.storage.destination() {
                Ok(value)=>value,
                Err(error)=>{self.settings_storage_error=true;self.set_settings_notice(error);return;},
            };
            // Reusing an existing profile loads its own preferences after restart;
            // never merge this window's draft or change OS startup registration.
            if matches!(destination.as_ref(), Some(super::storage_ui::Destination::Existing(_))) {
                self.storage.begin(destination.unwrap(), ctx);
                return;
            }
            if let Err(error) = self.settings_draft.validate() {
                self.settings_storage_error = true;
                self.set_settings_notice(uu_i18n::format!("无法应用：{error:#}"));
                return;
            }
            // Saving also reconciles a fresh default with the OS registration.
            if let Err(error) = super::app_startup::apply(self.settings_draft.app_autostart) {
                self.settings_storage_error = true;
                self.set_settings_notice(uu_i18n::format!("无法保存软件自启动：{error:#}"));
                return;
            }
            let wallpaper_changed = self.preferences.wallpaper_identity() != self.settings_draft.wallpaper_identity()
                || self.preferences.wallpaper_enabled != self.settings_draft.wallpaper_enabled;
            self.preferences = self.settings_draft.clone();
            self.preferences.use_application_hotkeys();
            self.persist_preferences();
            if !self.settings_storage_error {super::theme::apply_appearance(ctx,self.preferences.theme_preference,self.preferences.color_theme);uu_i18n::set_language(self.preferences.language);self.hud_cache.invalidate();self.set_settings_notice(uu_i18n::text("已保存应用设置"));ctx.request_repaint();}
            if !self.settings_storage_error {
                if let Some(destination)=destination {self.storage.begin(destination,ctx);}
            }
            if wallpaper_changed {
                self.background.sync(&self.preferences, ctx);
            }
        }
    }

    pub(super) fn open_stream_settings(&mut self) {
        self.snapshot_preferences();
        self.settings_draft=self.preferences.clone();
        self.stream_settings_open = true;
        self.about_open=false;
        self.native_ui.open=false;
        self.native_host.open=false;
        self.lan.host.open=false;
        self.displays.menu_open=false;
        self.stream_menu.open = false;
        self.context.memory_mut(|m| m.close_popup());
        self.release_all_keys();
        self.release_pointer_capture(&self.context.clone());
        self.context.request_repaint();
        for message in self
            .pointer
            .release_all(self.input_screen(self.selected_track))
        {
            self.send_input(message, 15);
        }
    }
    fn snapshot_preferences(&mut self) {
        // The launcher edits the profile itself; its unused playback controls
        // must never overwrite newly selected defaults.
        if self.stream_target.is_none() { return; }
        self.preferences.bitrate = self.bitrate_idx;
        self.preferences.custom_mbps = self.custom_mbps;
        self.preferences.resolution = self.resolution_idx;
        self.preferences.hud = self.hud;
        self.preferences.nested_shortcuts = self.nested_passthrough;
        let playback=self.audio_playback();
        self.preferences.volume=playback.volume;self.preferences.muted=playback.muted;
    }
    pub(super) fn persist_preferences(&mut self) {
        self.snapshot_preferences();
        if self.stream_target.is_some() {
            self.set_settings_notice(uu_i18n::text("已应用到当前串流"));
            return;
        }
        let result = Settings::path()
            .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("无法确定设置目录")))
            .and_then(|p| self.preferences.save(&p));
        self.settings_storage_error = result.is_err();
        let notice = match result {
            Ok(()) => uu_i18n::text("已保存应用设置").to_owned(),
            Err(error) => uu_i18n::format!("设置保存失败：{error}"),
        };
        self.set_settings_notice(notice);
    }
    pub(super) fn stream_settings_ui(&mut self, ctx: &egui::Context) {
        if !self.stream_settings_open {return;}
        self.expire_settings_notice(ctx);
        let dirty=self.settings_draft!=self.preferences;
        let gamepad_status=self.gamepad_status();
        let child=self.stream_target.is_some();
        let native=self.uses_engine_controls();
        let stats=self.controller.as_ref().map(|h|h.stats.clone());
        let actual_codec=stats.as_ref().map(|s|s.codec.lock().unwrap().clone());
        let local_display=self.local_display();let remote_refresh=self.confirmed_remote_refresh();
        let actual_size=stats.as_ref().filter(|s|s.native_quality_request.get().is_some_and(|r|r.bounds==self.settings_draft.resolved_bounds(local_display)))
            .map(|s|{let(w,h)=s.res();[w,h]});
        let remote=&mut self.remote_admin_ui;
        let actions=super::settings_page::show(ctx,&mut self.settings_draft,&mut self.settings_section,
            super::settings_page::State {
                native,
                host_managed_bitrate:self.client_support.host_managed_bitrate,max_fps:self.client_support.max_fps,
                codecs:Some(&self.client_support.codecs),rate_control_available:!child||stats.as_ref().is_some_and(|s|s.native_rate_response.lock().unwrap().is_some()),
                native_cursor:stats.as_ref().is_some_and(|s|s.native_cursor.supported()),
                streaming:self.stream_target.is_some(),
                save_profile_label:self.stream_target.as_ref().and_then(|target| match target.connection.base() {
                    super::sessions::ConnectionTarget::NativeProfile{..} => Some("保存到设备配置"),
                    super::sessions::ConnectionTarget::Plugin{..} => Some("保存到协议默认配置"),
                    _ => None,
                }),
                dirty,
                storage_error:self.settings_storage_error,notice:&self.settings_notice,
                presentation_vsync:self.presentation_vsync,
                gamepad_status:gamepad_status.as_deref(),
                actual_codec:actual_codec.as_deref(),
                actual_size,
                local_display,remote_refresh,
            },|ui,section|remote.show(ui,section,stats.as_deref()));
        if actions.back {self.workspace.discard_server_draft();self.stream_settings_open=false;ctx.request_repaint();}
        if actions.maximize {self.toggle_maximized(ctx);}
        if actions.reset {
            if child {self.settings_draft.client=ClientSettings::default();}
            else {
                let defaults=Settings::default();
                self.settings_draft.wallpaper_enabled=defaults.wallpaper_enabled;
                self.settings_draft.wallpaper_source=defaults.wallpaper_source;
                self.settings_draft.wallpaper_plugin=defaults.wallpaper_plugin;
                self.settings_draft.wallpaper_favorite=defaults.wallpaper_favorite;
                self.settings_draft.wallpaper_api=defaults.wallpaper_api;
                self.settings_draft.lan_discovery=defaults.lan_discovery;
                self.settings_draft.app_autostart=defaults.app_autostart;
                self.settings_draft.start_service_on_open=defaults.start_service_on_open;
                self.settings_draft.close_to_tray=defaults.close_to_tray;
                self.settings_draft.device_icon_size=defaults.device_icon_size;
                self.settings_draft.device_text_size=defaults.device_text_size;
                self.settings_draft.wallpaper_refresh=defaults.wallpaper_refresh;
                self.settings_draft.wallpaper_refresh_hours=defaults.wallpaper_refresh_hours;
                self.settings_draft.theme_preference=defaults.theme_preference;
                self.settings_draft.color_theme=defaults.color_theme;
                self.settings_draft.application_hotkeys=Some(Default::default());
            }
            if self.workspace.host.running() {
                self.settings_draft.lan_service_port=self.preferences.lan_service_port;
                self.settings_draft.lan_discovery_port=self.preferences.lan_discovery_port;
            }
        }
        if actions.about {self.open_about();}
        if actions.tutorial {self.onboarding_open = true;}
        if actions.previous_wallpaper && self.settings_draft.wallpaper_enabled{self.background.sync(&self.settings_draft,ctx);self.background.previous(ctx);}
        if actions.today_wallpaper && self.settings_draft.wallpaper_enabled{self.background.sync(&self.settings_draft,ctx);self.background.today(ctx);}
        if actions.next_wallpaper && self.settings_draft.wallpaper_enabled {self.background.sync(&self.settings_draft,ctx);self.background.next(ctx);}
        if actions.host {self.stream_settings_open=false;self.open_native_host();}
        let apply=actions.apply;
        let save_profile=actions.save_profile;
        let recover=actions.recover;
        if apply {
            if let Err(error)=self.settings_draft.validate() {self.set_settings_notice(uu_i18n::format!("无法应用：{error:#}"));return;}
            if !child {
                if let Err(error)=super::app_startup::apply(self.settings_draft.app_autostart){self.set_settings_notice(uu_i18n::format!("无法保存软件自启动：{error:#}"));return;}
            }
            let capture_changed=self.preferences.capture_values()!=self.settings_draft.capture_values();
            if self.preferences.hotkeys!=self.settings_draft.hotkeys {self.recover_input("hotkeys_changed");}
            let vsync_changed=self.preferences.vsync!=self.settings_draft.vsync;
            let view_only_changed = self.preferences.view_only != self.settings_draft.view_only;
            let exit_lock_changed = self.preferences.exit_lock != self.settings_draft.exit_lock;
            let fullscreen_changed = self.preferences.start_fullscreen != self.settings_draft.start_fullscreen;
            self.preferences=self.settings_draft.clone();
            if child {
                if view_only_changed { self.set_stream_view_only(self.preferences.view_only); }
                self.stream_menu.visible = self.preferences.floating_menu;
                if fullscreen_changed && self.fullscreen != self.preferences.start_fullscreen {
                    self.toggle_fullscreen(ctx);
                }
                if let Some(handle) = self.controller.as_ref() {
                    handle.stats.remote_privacy.configure(self.preferences.remote_privacy);
                }
                if exit_lock_changed { self.set_stream_exit_lock(self.preferences.exit_lock); }
            }
            if vsync_changed {self.set_presentation_vsync(ctx,self.preferences.vsync);}
            self.preferences.use_application_hotkeys();
            self.release_pointer_capture(ctx);
            self.target_fps = self.preferences.fps;
            self.fps_draft = self.target_fps;
            self.bitrate_idx = self.preferences.bitrate;
            self.custom_mbps = self.preferences.custom_mbps;
            self.resolution_idx = self.preferences.resolution;
            self.hud = self.preferences.hud;
            self.nested_passthrough = self.preferences.nested_shortcuts;
            self.set_audio_playback(self.preferences.muted,self.preferences.volume);
            if recover && self.stream_target.is_none() {
                self.snapshot_preferences();
                let result = Settings::path().ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("无法确定设置目录")))
                    .and_then(|path|self.preferences.backup_and_save(&path));
                self.settings_storage_error = result.is_err();
                let notice = match result {
                    Ok(Some(path)) => uu_i18n::format!("已保存。原设置已备份为 {}",path.file_name().unwrap_or_default().to_string_lossy()),
                    Ok(None) => uu_i18n::text("设置文件已恢复正常，当前设置已保存").into(),
                    Err(error) => uu_i18n::format!("设置恢复失败：{error}"),
                };
                self.set_settings_notice(notice);
            } else { self.persist_preferences(); }
            if !self.settings_storage_error {super::theme::apply_appearance(ctx,self.preferences.theme_preference,self.preferences.color_theme);self.hud_cache.invalidate();}
            if capture_changed {self.send_capture_settings();}
            if save_profile {
                if let Err(error) = self.save_stream_profile_settings() {
                    self.settings_storage_error = true;
                    self.set_settings_notice(uu_i18n::format!("无法保存到设备配置：{error:#}"));
                } else {
                    self.set_settings_notice(uu_i18n::text(if self.stream_target.as_ref().is_some_and(|t| !t.is_native()) {
                        "已保存到协议默认配置"
                    } else if self.stream_target.as_ref().and_then(|target|target.connection.display_client_key()).is_some() {
                        "已保存到此显示器的客户端配置；下次连接继续使用"
                    } else {
                        "已保存到设备配置；下次连接继续使用"
                    }));
                }
            }
        }
    }

    fn save_stream_profile_settings(&mut self) -> anyhow::Result<()> {
        let target=self.stream_target.as_ref().ok_or_else(||anyhow::anyhow!("{}",uu_i18n::format!("当前串流没有可编辑的设备配置")))?;
        if let super::sessions::ConnectionTarget::Plugin { plugin, .. } = target.connection.base() {
            return self.plugins.save_client(plugin, self.preferences.client.clone());
        }
        let store = self
            .workspace
            .store
            .clone()
            .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("设备配置不可用")))?;
        save_profile_client_settings(&store,&target.connection,self.preferences.client.clone())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wallpaper_reorganization_preserves_the_selected_source() {
        let directory=std::env::temp_dir().join(format!("eclipse-wallpaper-migrate-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path=directory.join("settings.json");
        for (plugin,source) in [("wallpaper-pipw","anime"),("wallpaper-wallhaven","wallhaven"),("wallpapers","anime")] {
            std::fs::write(&path,format!(r#"{{"wallpaper_source":"plugin","wallpaper_plugin":{{"plugin":"{plugin}","source":"{source}"}}}}"#)).unwrap();
            let value=super::Settings::load(&path).unwrap();
            assert_eq!(value.wallpaper_plugin.as_ref().unwrap().plugin,"wallpaper-collects");
            assert_eq!(value.wallpaper_plugin.as_ref().unwrap().source,source);
        }
        std::fs::write(&path,r#"{"wallpaper_source":"plugin","wallpaper_plugin":{"plugin":"wallpaper-bing","source":"daily"}}"#).unwrap();
        let value=super::Settings::load(&path).unwrap();
        assert_eq!(value.wallpaper_source,super::WallpaperSource::Bing);assert!(value.wallpaper_plugin.is_none());
        std::fs::write(&path,r#"{"wallpaper_source":"photography","wallpaper_plugin":{"plugin":"wallpaper-bing","source":"daily"}}"#).unwrap();
        let value=super::Settings::load(&path).unwrap();
        assert_eq!(value.wallpaper_source,super::WallpaperSource::Photography);
        std::fs::remove_dir_all(directory).unwrap();
    }

    use super::*;
    #[test]
    fn resolution_preferences_survive_save_and_reopen() {
        use uu_core::client_settings::CUSTOM_RESOLUTION;
        let root=std::env::temp_dir().join(format!("eclipse-resolution-settings-{}",uuid::Uuid::new_v4()));
        for resolution in 0..=CUSTOM_RESOLUTION {
            let path=root.join(format!("resolution-{resolution}.json"));
            let mut settings=Settings::default();
            settings.resolution=resolution;
            settings.custom_resolution=if resolution==CUSTOM_RESOLUTION {[1280,720]}else{[1920,1080]};
            settings.save(&path).unwrap();
            let reopened=Settings::load(&path).unwrap();
            assert_eq!(reopened.resolution,resolution,"saved resolution {resolution} must survive reopening");
            assert_eq!(reopened.custom_resolution,settings.custom_resolution);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolution_load_clamps_only_values_above_the_supported_range() {
        use uu_core::client_settings::CUSTOM_RESOLUTION;
        let root=std::env::temp_dir().join(format!("eclipse-resolution-bound-{}",uuid::Uuid::new_v4()));
        let path=root.join("gui-settings.yaml");
        std::fs::create_dir(&root).unwrap();
        for resolution in [CUSTOM_RESOLUTION+1,usize::MAX] {
            let mut settings=Settings::default();
            settings.resolution=resolution;settings.custom_resolution=[1280,720];
            let original=serde_json::to_vec(&settings).unwrap();
            std::fs::write(&path,&original).unwrap();
            let reopened=Settings::load(&path).unwrap();
            assert_eq!(reopened.resolution,CUSTOM_RESOLUTION);
            assert_eq!(reopened.custom_resolution,[1280,720]);
            assert_eq!(std::fs::read(&path).unwrap(),original,"loading must not rewrite stored settings");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_startup_is_independent_of_login_and_persists_an_explicit_opt_out() {
        let mut settings=Settings::default();
        assert_eq!(settings.start_service_on_open,Some(true));
        assert!(!settings.app_autostart);
        settings.start_service_on_open=Some(false);
        let saved=serde_json::to_value(&settings).unwrap();
        assert_eq!(serde_json::from_value::<Settings>(saved.clone()).unwrap().start_service_on_open,Some(false));
        let mut old=saved;old.as_object_mut().unwrap().remove("start_service_on_open");
        assert_eq!(serde_json::from_value::<Settings>(old).unwrap().start_service_on_open,None);
    }
    #[test]
    fn application_theme_defaults_light_and_preserves_explicit_saved_choices() {
        let root=std::env::temp_dir().join(format!("eclipse-application-theme-{}",uuid::Uuid::new_v4()));
        let path=root.join("gui-settings.yaml");
        std::fs::create_dir(&root).unwrap();
        let mut legacy=serde_json::to_value(Settings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("theme_preference");
        legacy.as_object_mut().unwrap().remove("color_theme");
        legacy["wallpaper_enabled"]=false.into();
        let original=serde_json::to_vec(&legacy).unwrap();std::fs::write(&path,&original).unwrap();
        let mut settings=Settings::load(&path).unwrap();
        assert_eq!(settings.theme_preference,egui::ThemePreference::Light);
        assert_eq!(settings.color_theme,super::super::theme::ColorTheme::SkyBlue);
        assert!(!settings.wallpaper_enabled);
        assert_eq!(std::fs::read(&path).unwrap(),original,"loading a legacy configuration must not rewrite it");
        for preference in super::super::theme::PREFERENCES {
            for color in super::super::theme::COLOR_THEMES {
                settings.theme_preference=preference;settings.color_theme=color;settings.save(&path).unwrap();
                let reopened=Settings::load(&path).unwrap();
                assert_eq!(reopened.theme_preference,preference);
                assert_eq!(reopened.color_theme,color);
                assert!(!reopened.wallpaper_enabled);
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_client_save_cannot_replace_global_theme_with_its_snapshot() {
        let root=std::env::temp_dir().join(format!("eclipse-theme-profile-{}",uuid::Uuid::new_v4()));
        let path=root.join("gui-settings.yaml");
        let mut global=Settings::default();global.theme_preference=egui::ThemePreference::Dark;
        global.save(&path).unwrap();
        let mut stream=Settings::load(&path).unwrap();
        global.theme_preference=egui::ThemePreference::System;global.color_theme=super::super::theme::ColorTheme::LightBlue;global.save(&path).unwrap();
        stream.fps=120;stream.save_client(&path).unwrap();
        let reopened=Settings::load(&path).unwrap();
        assert_eq!(reopened.theme_preference,egui::ThemePreference::System);
        assert_eq!(reopened.color_theme,super::super::theme::ColorTheme::LightBlue);
        assert_eq!(stream.color_theme,super::super::theme::ColorTheme::SkyBlue);
        assert_eq!(reopened.fps,120);
        assert_eq!(stream.theme_preference,egui::ThemePreference::Dark,"the fixture must actually contain a stale explicit choice");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn virtual_creation_presets_migrate_save_and_survive_stale_stream_preferences() {
        let root=std::env::temp_dir().join(format!("eclipse-display-specs-{}",uuid::Uuid::new_v4()));
        let path=root.join("gui-settings.yaml");
        let legacy=Settings::default();
        let mut old=serde_json::to_value(&legacy).unwrap();old.as_object_mut().unwrap().remove("virtual_display_presets");
        std::fs::create_dir(&root).unwrap();let original=serde_json::to_vec(&old).unwrap();std::fs::write(&path,&original).unwrap();
        let mut stale=Settings::load(&path).unwrap();assert_eq!(stale.virtual_display_presets,Default::default());
        assert_eq!(std::fs::read(&path).unwrap(),original,"legacy loading must not rewrite preferences");
        let mut launcher=stale.clone();
        launcher.virtual_display_presets.items[1].name="Wide HDR".into();
        launcher.virtual_display_presets.items[1].spec=uu_core::virtual_display::Spec {width:3440,height:1440,refresh_millihz:59_940,hdr:true};
        launcher.virtual_display_presets.default=launcher.virtual_display_presets.items[1].id;
        launcher.wallpaper_enabled=false;launcher.save(&path).unwrap();
        stale.fps=120;stale.save_client(&path).unwrap();
        let reopened=Settings::load(&path).unwrap();
        assert_eq!(reopened.virtual_display_presets,launcher.virtual_display_presets);
        assert!(!reopened.wallpaper_enabled);assert_eq!(reopened.fps,120);
        let mut bad=serde_json::to_value(&reopened).unwrap();bad["virtual_display_presets"]["items"][0]["spec"]["width"]=0.into();
        let bytes=serde_json::to_vec(&bad).unwrap();std::fs::write(&path,&bytes).unwrap();
        assert!(Settings::load(&path).is_err());assert!(reopened.save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),bytes,"invalid preset storage must remain recoverable");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn virtual_profile(id:&str)->super::super::sessions::ConnectionTarget {
        use super::super::sessions::{ConnectionTarget,VirtualDisplayTarget};
        ConnectionTarget::NativeVirtual {
            connection:Box::new(ConnectionTarget::NativeProfile{id:id.into(),snapshot:"generated-launch.json".into()}),
            virtual_display:VirtualDisplayTarget{id:uuid::Uuid::new_v4(),spec:Default::default(),persistent:false},
        }
    }
    #[test]
    fn virtual_view_saves_only_its_display_settings_and_preserves_base_presets() {
        use uu_core::{client_settings::NamedClientSettings,device_book::{Destination,Profile,Route,Store}};
        let root=std::env::temp_dir().join(format!("eclipse-virtual-preset-{}",uuid::Uuid::new_v4()));
        let store=Store::open(&root).unwrap();
        let mut profile=Profile::new("Generated host",Destination::Ip{address:"192.0.2.10:47998".into(),legacy_device:None});
        let chosen=NamedClientSettings::new("Desktop",ClientSettings::default());
        let mut other=NamedClientSettings::new("Other preset",ClientSettings::default());other.settings.fps=30;
        profile.selected_client=Some(chosen.id.clone());profile.client_configs=vec![chosen.clone(),other.clone()];
        let id=profile.id.clone();store.save_device(profile.clone()).unwrap();
        let target=virtual_profile(&id);
        // A launcher can update device fields while the temporary view is open.
        profile.name="Renamed while streaming".into();
        let route=Route::new(Destination::Ip{address:"192.0.2.11:47998".into(),legacy_device:None});
        profile.selected_route=route.id.clone();profile.routes.push(route);
        store.save_device(profile.clone()).unwrap();store.record_connected(&id,123).unwrap();
        let mut client=ClientSettings::default();client.fps=165;client.volume=41;
        client.remote_privacy.blank_screen = true;
        client.remote_privacy.mute_speakers = false;
        client.view_only = true;
        let mut expected=serde_json::to_value(store.read().unwrap()).unwrap();
        expected["devices"][0]["display_clients"]=serde_json::json!([{"target":target.display_client_key().unwrap(),"settings":client}]);
        save_profile_client_settings(&store,&target,client).unwrap();
        assert_eq!(serde_json::to_value(store.read().unwrap()).unwrap(),expected);
        let stored=std::fs::read_to_string(root.join("connections.yaml")).unwrap();
        assert!(stored.contains(&format!("virtual:{}",target.virtual_display().unwrap().id)));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn virtual_view_creates_one_display_profile_and_rejected_saves_preserve_storage() {
        use uu_core::device_book::{Destination,Profile,Store};
        let root=std::env::temp_dir().join(format!("eclipse-virtual-new-preset-{}",uuid::Uuid::new_v4()));
        let store=Store::open(&root).unwrap();
        let profile=Profile::new("Generated host",Destination::Ip{address:"192.0.2.12:47998".into(),legacy_device:None});
        let id=profile.id.clone();store.save_device(profile).unwrap();
        let target=virtual_profile(&id);
        let mut client=ClientSettings::default();client.fps=120;
        save_profile_client_settings(&store,&target,client.clone()).unwrap();
        let first=store.read().unwrap();let profile=first.device(&id).unwrap();
        assert!(profile.client_configs.is_empty());assert!(profile.selected_client.is_none());
        assert_eq!(profile.display_clients.len(),1);
        assert_eq!(profile.display_clients[0].target,target.display_client_key().unwrap());
        assert_eq!(profile.display_clients[0].settings,client);
        client.fps=144;save_profile_client_settings(&store,&target,client.clone()).unwrap();
        let second=store.read().unwrap();let profile=second.device(&id).unwrap();
        assert!(profile.client_configs.is_empty());assert_eq!(profile.display_clients.len(),1);
        assert_eq!(profile.display_clients[0].settings,client);
        let path=root.join("connections.yaml");let before=std::fs::read(&path).unwrap();
        client.fps=0;
        assert!(save_profile_client_settings(&store,&target,client).is_err());
        assert!(save_profile_client_settings(&store,&super::super::sessions::ConnectionTarget::NativeDevice(uuid::Uuid::new_v4().to_string()),ClientSettings::default()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),before);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn legacy_wallpaper_urls_migrate_without_rewriting_the_original() {
        let root=std::env::temp_dir().join(format!("eclipse-wallpaper-settings-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path=root.join("gui-settings.yaml");
        for (json,expected,url) in [
            (r#"{}"#,WallpaperSource::Photography,PHOTOGRAPHY_WALLPAPER),
            (r#"{"wallpaper_api":"https://picsum.photos/1920/1080"}"#,WallpaperSource::Photography,PHOTOGRAPHY_WALLPAPER),
            (r#"{"wallpaper_api":"https://img-api.pipw.top/"}"#,WallpaperSource::CustomApi,"https://img-api.pipw.top/"),
            (r#"{"wallpaper_api":" https://example.invalid/wallpaper?type=landscape "}"#,WallpaperSource::CustomApi,"https://example.invalid/wallpaper?type=landscape"),
            (r#"{"wallpaper_source":"custom_api","wallpaper_api":"https://img-api.pipw.top"}"#,WallpaperSource::CustomApi,"https://img-api.pipw.top"),
        ] {
            std::fs::write(&path,json).unwrap();
            let loaded=Settings::load(&path).unwrap();
            assert_eq!(loaded.wallpaper_source,expected);
            assert_eq!(loaded.wallpaper_url(),url);
            assert_eq!(std::fs::read(&path).unwrap(),json.as_bytes());
            loaded.save(&path).unwrap();
            assert_eq!(Settings::load(&path).unwrap(),loaded);
        }
        std::fs::write(&path,r#"{"wallpaper_source":"unknown"}"#).unwrap();
        assert!(Settings::load(&path).is_err());
        for duplicate in [
            r#"{"wallpaper_api":"https://example.invalid/first","wallpaper_api":"https://example.invalid/second"}"#,
            r#"{"wallpaper_source":"photography","wallpaper_source":"anime"}"#,
        ] {
            std::fs::write(&path,duplicate).unwrap();
            assert!(Settings::load(&path).is_err());
            assert!(Settings::default().save(&path).is_err());
            assert_eq!(std::fs::read(&path).unwrap(),duplicate.as_bytes());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wallpaper_builtin_sources_retain_custom_url_and_validate_only_active_api() {
        let mut settings=Settings {wallpaper_source:WallpaperSource::Photography,wallpaper_api:"invalid custom draft".into(),..Default::default()};
        assert_eq!(settings.wallpaper_url(),PHOTOGRAPHY_WALLPAPER);
        assert!(settings.validate().is_ok());
        settings.wallpaper_source=WallpaperSource::Plugin;
        assert_eq!(settings.wallpaper_url(),"plugin");
        assert_eq!(settings.wallpaper_api,"invalid custom draft");
        assert!(settings.validate().is_ok());
        settings.wallpaper_source=WallpaperSource::CustomApi;
        assert!(settings.validate().is_err());
        for invalid in ["file:///tmp/wallpaper.png","https://name:secret@example.invalid/image"] {
            settings.wallpaper_api=invalid.into();
            assert!(settings.validate().is_err());
        }
        settings.wallpaper_api="  https://example.invalid/image  ".into();
        assert!(settings.validate().is_ok());
        assert_eq!(settings.wallpaper_url(),"https://example.invalid/image");
        super::super::settings_page::SoftwareSection::Appearance.reset(&mut settings);
        assert_eq!(settings.wallpaper_source,WallpaperSource::Photography);
        assert_eq!(settings.wallpaper_url(),PHOTOGRAPHY_WALLPAPER);
    }

    #[test]
    fn plugin_wallpaper_selection_round_trips_without_loading_its_provider() {
        let mut settings=Settings::default();
        settings.wallpaper_source=WallpaperSource::Plugin;
        settings.wallpaper_plugin=Some(super::super::wallpaper_plugins::Selection{plugin:"example".into(),source:"artwork".into()});
        assert_eq!(settings.wallpaper_identity(),"plugin://example/artwork");
        assert!(settings.validate().is_ok());
        let reopened:Settings=serde_json::from_slice(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert_eq!(reopened.wallpaper_plugin,settings.wallpaper_plugin);
    }

    #[test]
    fn legacy_vsync_chord_owner_keeps_the_whole_settings_file_loadable() {
        use uu_core::hotkeys::{Action,Chord};
        let root=std::env::temp_dir().join(format!("eclipse-legacy-vsync-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();let path=root.join("gui-settings.yaml");
        let mut legacy=Settings::default();legacy.fps=144;legacy.vsync=false;
        legacy.client.hotkeys.set(Action::Stats,vec![Chord::ctrl_alt(0x56)]);
        // Reproduce a valid pre-VSync-action file without validating it against
        // the new command before the reader has had a chance to migrate it.
        let original=serde_json::to_vec(&legacy).unwrap();std::fs::write(&path,&original).unwrap();
        let restored=Settings::load(&path).unwrap();
        assert_eq!(restored.fps,144);assert!(!restored.vsync);
        assert_eq!(restored.application_hotkeys().chords(Action::Stats),&[Chord::ctrl_alt(0x56)]);
        assert!(restored.application_hotkeys().chords(Action::Vsync).is_empty());
        assert_eq!(std::fs::read(&path).unwrap(),original,"loading needs no backup/rewrite/recovery");
        restored.save(&path).unwrap();assert_eq!(Settings::load(&path).unwrap().application_hotkeys(),restored.application_hotkeys());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn application_bindings_migrate_and_survive_stream_saves() {
        use uu_core::hotkeys::{Action,Chord};
        let root=std::env::temp_dir().join(format!("eclipse-application-keys-{}",uuid::Uuid::new_v4()));
        let path=root.join("gui-settings.yaml");
        let mut legacy=Settings::default();
        legacy.client.hotkeys.set(Action::Stats,vec![Chord::ctrl_alt(0x54)]);
        legacy.save(&path).unwrap();
        let mut stream=Settings::load(&path).unwrap();
        assert_eq!(stream.application_hotkeys().chords(Action::Stats),&[Chord::ctrl_alt(0x54)]);
        let mut launcher=stream.clone();
        let mut global=launcher.application_hotkeys().clone();
        global.set(Action::Stats,vec![Chord::ctrl_alt(0x4a)]);
        launcher.application_hotkeys=Some(global.clone());launcher.save(&path).unwrap();
        stream.client.hotkeys=Default::default();stream.fps=165;
        stream.save_client(&path).unwrap();
        let mut reopened=Settings::load(&path).unwrap();
        assert_eq!(reopened.application_hotkeys(),&global);
        assert_eq!(reopened.fps,165);
        reopened.use_application_hotkeys();assert_eq!(reopened.client.hotkeys,global);
        let mut watch=ApplicationWatch::default();let until=std::time::Instant::now()+std::time::Duration::from_secs(2);
        while watch.changed(&path).is_none(){assert!(std::time::Instant::now()<until);std::thread::sleep(std::time::Duration::from_millis(5));}
        assert!(watch.changed(&path).is_none());drop(watch);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn bitrate_preview_waits_for_unknown_geometry_and_uses_negotiated_codec() {
        let mut settings=ClientSettings::default();
        assert_eq!(recommended_bitrate(&settings,None,None),None);
        assert_eq!(recommended_bitrate(&settings,Some([3840,2160]),Some("video/AV1")),Some(48_000));
        settings.fps=120;
        assert_eq!(recommended_bitrate(&settings,Some([3840,2160]),Some("video/AV1")),Some(67_900));
        settings.codec=CodecPreference::Pyrowave;settings.resolution=1;settings.fps=60;
        assert_eq!(recommended_bitrate(&settings,None,Some("video/AV1")),Some(170_200));
        assert_eq!(bitrate_label(0,true),bitrate_label(5,true));
        assert_eq!(bitrate_label(5,false),bitrate_label(0,false));
    }
    #[test]
    fn compatibility_preferences_survive_reopen_without_reverting_launcher_settings() {
        let root=std::env::temp_dir().join(format!("eclipse-client-settings-{}",uuid::Uuid::new_v4()));
        let path=root.join("gui-settings.yaml");
        let mut stream=Settings::default();
        assert_eq!(serde_json::from_str::<Settings>(r#"{"show_input_status":true}"#).unwrap().device_icon_size,230.);
        assert!(!serde_json::from_str::<Settings>("{}").unwrap().close_to_tray);
        stream.save(&path).unwrap();
        let mut launcher=Settings::load(&path).unwrap();
        launcher.device_icon_size=160.;launcher.device_text_size=22.;
        launcher.wallpaper_refresh=WallpaperRefresh::Never;launcher.wallpaper_refresh_hours=12;
        launcher.close_to_tray=true;
        launcher.wallpaper_enabled=false;
        launcher.wallpaper_source=WallpaperSource::Favorites;
        launcher.wallpaper_favorite=Some("f".repeat(64));
        launcher.wallpaper_api="https://custom.example.invalid/wallpaper".into();
        launcher.lan_discovery=false;
        launcher.save(&path).unwrap();
        stream.codec=CodecPreference::Hevc;
        stream.fps=120;
        stream.vsync=false;
        stream.save_client(&path).unwrap();
        let reopened=Settings::load(&path).unwrap();
        assert_eq!(reopened.client,stream.client);
        assert!(!reopened.wallpaper_enabled);
        assert_eq!(reopened.wallpaper_source,WallpaperSource::Favorites);
        assert_eq!(reopened.wallpaper_favorite,Some("f".repeat(64)));
        assert_eq!(reopened.wallpaper_api,"https://custom.example.invalid/wallpaper");
        assert!(!reopened.lan_discovery);
        assert_eq!(reopened.device_icon_size,160.);assert_eq!(reopened.device_text_size,22.);
        assert_eq!(reopened.wallpaper_refresh,WallpaperRefresh::Never);assert_eq!(reopened.wallpaper_refresh_hours,12);
        assert!(reopened.close_to_tray);
        std::fs::write(&path,b"broken").unwrap();
        assert!(stream.save_client(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),b"broken");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn lan_ports_persist_and_invalid_ports_preserve_the_original_file() {
        let root=std::env::temp_dir().join(format!("eclipse-port-settings-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path=root.join("gui-settings.yaml");
        let mut settings=Settings::default();
        assert!(serde_json::from_str::<Settings>("{}").unwrap().lan_discovery);
        settings.lan_discovery=false;
        settings.lan_service_port=51000;
        settings.lan_discovery_port=51001;
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(),settings);
        let invalid=br#"{"lan_service_port":0}"#;
        std::fs::write(&path,invalid).unwrap();
        assert!(Settings::load(&path).is_err());
        assert!(settings.save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),invalid);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cursor_modes_migrate_legacy_settings_and_keep_display_ownership() {
        for (json,expected) in [(r#"{}"#,CursorMode::Remote),
            (r#"{"remote_cursor":false}"#,CursorMode::Both),
            (r#"{"remote_cursor":true}"#,CursorMode::Remote),
            (r#"{"cursor_mode":"local"}"#,CursorMode::Both),
            (r#"{"cursor_mode":"remote"}"#,CursorMode::Remote),
            (r#"{"cursor_mode":"both"}"#,CursorMode::Both),
            (r#"{"cursor_mode":"hidden"}"#,CursorMode::Remote)] {
            let settings:Settings=serde_json::from_str(json).unwrap();
            assert_eq!(settings.cursor_mode,expected);
            let saved=serde_json::to_value(&settings).unwrap();
            assert!(saved.get("remote_cursor").is_none());
            assert_eq!(serde_json::from_value::<Settings>(saved).unwrap(),settings);
        }
        let mut mode=CursorMode::Remote;
        for expected in CursorMode::ALL {
            assert_eq!(mode,expected);
            assert_eq!(mode.local(),mode==CursorMode::Both);
            assert!(mode.remote());
            assert!(mode.local_visible(false));
            assert_eq!(mode.local_visible(true),mode==CursorMode::Both);
            mode=mode.next();
        }
        assert_eq!(mode,CursorMode::Remote);
        assert!(serde_json::from_str::<Settings>(r#"{"cursor_mode":"unknown"}"#).is_err());
    }

    #[test]
    fn automatic_save_preserves_corrupt_settings_and_requires_explicit_backup() {
        let root = std::env::temp_dir().join(format!("uu-settings-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("gui-settings.yaml");
        let original = br#"{"volume":"private-fixture-marker"}"#;
        std::fs::write(&path, original).unwrap();
        let mut current = Settings::default();
        current.hud = true;
        let error = current.save(&path).unwrap_err().to_string();
        assert!(!error.contains("private-fixture-marker"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        let backup = current.backup_and_save(&path).unwrap().unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        assert_eq!(Settings::load(&path).unwrap(), current);
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            for file in [&path, &backup] {
                assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        assert!(current.backup_and_save(&path).unwrap().is_none());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn settings_changed_by_another_window_are_rechecked_before_save() {
        let root = std::env::temp_dir().join(format!("uu-settings-recheck-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("gui-settings.yaml");
        Settings::default().save(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        std::fs::write(&path, b"partial replacement").unwrap();
        assert!(loaded.save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"partial replacement");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn settings_size_limits_and_failed_backups_do_not_replace_originals() {
        let root = std::env::temp_dir().join(format!("uu-settings-size-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("gui-settings.yaml");
        let data = vec![b' '; 1024 * 1024 + 1];
        std::fs::write(&path, &data).unwrap();
        assert!(Settings::load(&path).is_err());
        assert!(Settings::default().backup_and_save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(Settings::default().backup_and_save(&path).is_err());
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn yaml_preferences_migrate_once_and_keep_a_damaged_canonical_file() {
        let root=std::env::temp_dir().join(format!("eclipse-yaml-settings-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let yaml=root.join("gui-settings.yaml");
        let json=yaml.with_extension("json");
        let original=br#"{"fps":87,"volume":61}"#;
        std::fs::write(&json,original).unwrap();
        assert_eq!(Settings::load(&yaml).unwrap().fps,87);
        assert_eq!(std::fs::read(&json).unwrap(),original);
        assert!(std::fs::read_to_string(&yaml).unwrap().contains("fps: 87"));
        std::fs::write(&yaml,b"fps: 72\nvolume: 34\n").unwrap();
        let latest=Settings::load(&yaml).unwrap();
        assert_eq!((latest.fps, latest.volume),(72,34));
        std::fs::write(&yaml,b"fps: [").unwrap();
        assert!(latest.save(&yaml).is_err());
        assert_eq!(std::fs::read(&yaml).unwrap(),b"fps: [");
        let backup=latest.backup_and_save(&yaml).unwrap().unwrap();
        assert_eq!(std::fs::read(backup).unwrap(),b"fps: [");
        assert_eq!(Settings::load(&yaml).unwrap().fps,72);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_settings_keep_defaults_and_repeated_save_replaces_atomically() {
        let dir = std::env::temp_dir().join(format!("uu-settings-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("gui.json");
        std::fs::write(&p, br#"{"fps":120,"volume":500,"bitrate":99}"#).unwrap();
        let mut s = Settings::load(&p).unwrap();
        assert_eq!(s.fps, 120);
        assert_eq!(s.volume, 100);
        assert!(s.capture_keyboard);
        assert_eq!(s.display_mode,uu_core::screen_control::DisplayMode::Preserve);
        assert_eq!(s.bitrate, 6);
        s.save(&p).unwrap();
        s.fps = 90;
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p).unwrap(), s);
        std::fs::write(&p, b"invalid").unwrap();
        assert!(Settings::load(&p).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn application_language_migrates_and_survives_stream_preference_saves() {
        let root=std::env::temp_dir().join(format!("eclipse-language-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();let path=root.join("settings.json");
        std::fs::write(&path,b"{\"fps\":60}").unwrap();
        let mut stream=Settings::load(&path).unwrap();assert_eq!(stream.language,uu_i18n::Language::Chinese);
        let mut app=stream.clone();app.language=uu_i18n::Language::English;app.save(&path).unwrap();
        stream.fps=120;stream.save_client(&path).unwrap();
        let latest=Settings::load(&path).unwrap();assert_eq!(latest.language,uu_i18n::Language::English);assert_eq!(latest.fps,120);
        let json=serde_json::to_value(uu_core::client_settings::ClientSettings::default()).unwrap();assert!(json.get("language").is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

}

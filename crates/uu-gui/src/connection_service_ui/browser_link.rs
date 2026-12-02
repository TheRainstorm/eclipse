//! Local issuance of a single-use browser session with a fixed screen and quality.
use super::{account::runtime, received};
use crate::theme;
use eframe::egui;
use std::{collections::HashMap, sync::mpsc, time::{Duration, SystemTime, UNIX_EPOCH}};
use uu_core::{
    device_book::Store,
    internet::account_client::{self, BrowserLink, BrowserShareBitrate, BrowserShareProfile},
    native::{self, CaptureMonitor},
    native_quality::RateMode,
    Config,
};
use uu_i18n::text;

#[derive(Default)]
pub(super) struct Links {
    open: Option<(String, String)>,
    drafts: HashMap<String, Share>,
}

#[derive(Default)]
struct Share {
    page: String,
    remembered_page: bool,
    link: Option<BrowserLink>,
    job: Option<mpsc::Receiver<Result<Option<BrowserLink>, String>>>,
    notice: String,
    monitors: Vec<CaptureMonitor>,
    monitor_job: Option<mpsc::Receiver<Result<Vec<CaptureMonitor>, String>>>,
    draft: Draft,
    advanced: bool,
}
struct Draft {
    monitor: Option<String>,
    limit_size: bool,
    bounds: [u32; 2],
    fps: u32,
    target: u32,
    peak: u32,
    rate: RateMode,
    minutes: u32,
    control: bool,
}
impl Default for Draft {
    fn default() -> Self {
        Self {monitor:None,limit_size:true,bounds:[1280,720],fps:30,target:4_000,peak:6_000,
            rate:RateMode::Vbr,minutes:15,control:false}
    }
}
impl Draft {
    fn preset(&self) -> Option<Preset> {
        PRESETS.into_iter().find(|preset| self.limit_size
            && (self.bounds, self.fps, self.target, self.peak, self.rate)
                == (preset.bounds, 30, preset.target, preset.peak, RateMode::Vbr))
    }
    fn set_preset(&mut self, preset: Preset) {
        self.limit_size = true;
        self.bounds = preset.bounds;
        self.fps = 30;
        self.target = preset.target;
        self.peak = preset.peak;
        self.rate = RateMode::Vbr;
    }

    fn profile(&self) -> BrowserShareProfile {
        BrowserShareProfile {
            monitor: self.monitor.clone(),
            bounds: self.limit_size.then_some(self.bounds),
            fps: Some(self.fps),
            bitrate: Some(BrowserShareBitrate {
                target_kbps: self.target,
                peak_kbps: (self.rate == RateMode::Vbr).then_some(self.peak),
            }),
            control: self.control,
        }
    }
}

#[derive(Clone, Copy)]
struct Preset {
    label: &'static str,
    bounds: [u32; 2],
    target: u32,
    peak: u32,
}
const PRESETS: [Preset; 3] = [
    Preset {label: "540p · 30 fps", bounds: [960, 540], target: 2_000, peak: 3_000},
    Preset {label: "720p · 30 fps", bounds: [1280, 720], target: 4_000, peak: 6_000},
    Preset {label: "1080p · 30 fps", bounds: [1920, 1080], target: 7_000, peak: 10_000},
];

fn valid_page(value: &str) -> bool {
    url::Url::parse(value.trim()).ok().is_some_and(|url| url.scheme() == "https"
        && url.host().is_some() && url.username().is_empty() && url.password().is_none()
        && url.query().is_none() && url.fragment().is_none())
}

impl Links {
    pub(super) fn open(&mut self, ctx: &egui::Context, address: &str, name: String) {
        let state = self.drafts.entry(address.to_owned()).or_insert_with(|| {
            let page = ctx.data_mut(|data| data.get_persisted::<String>(page_id(address)))
                .filter(|url| valid_page(url)).unwrap_or_default();
            Share { remembered_page: !page.is_empty(), page, ..Default::default() }
        });
        if state.monitor_job.is_none() {
            state.refresh_monitors(ctx.clone());
        }
        self.open = Some((address.to_owned(), name));
    }

    pub(super) fn is_open(&self) -> bool { self.open.is_some() }

    pub(super) fn show(&mut self, ctx: &egui::Context, config: Option<&Config>) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        for (address, share) in &mut self.drafts {
            let already_issued = share.link.is_some();
            share.poll();
            if !already_issued && share.link.is_some() && valid_page(&share.page) {
                share.remembered_page = true;
                ctx.data_mut(|data| {
                    data.insert_persisted(page_id(address), share.page.trim().to_owned());
                });
            }
            share.expire(now);
        }
        let Some((address, name)) = self.open.as_ref() else { return };
        let Some(config) = config else {
            self.open = None;
            return;
        };
        let share = self.drafts.get_mut(address).expect("open share owns a draft");
        if share.dialog(ctx, name, config, address, now) {
            self.open = None;
        }
    }
}

fn page_id(address: &str) -> egui::Id { egui::Id::new(("eclipse-share-viewer-page", address)) }

impl Share {
    fn expire(&mut self, now: u64) {
        if self.link.as_ref().is_some_and(|link| link.expires_unix <= now) {
            self.link = None;
            self.notice = text("分享链接已到期，可以创建新链接。").into();
        }
    }
    fn poll(&mut self) {
        if let Some(result) = received(&self.job) {
            self.job = None;
            match result.and_then(|outcome| outcome) {
                Ok(link) => {
                    self.notice = if link.is_some() { String::new() } else { text("浏览器链接已撤销").into() };
                    self.link = link;
                }
                Err(error) => self.notice = error,
            }
        }
        if let Some(result) = received(&self.monitor_job) {
            self.monitor_job = None;
            match result.and_then(|monitors| monitors) {
                Ok(monitors) => self.monitors = monitors,
                Err(error) => self.notice = error,
            }
        }
    }

    fn refresh_monitors(&mut self, ctx: egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.monitor_job = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(native::monitors().map_err(|error| error.to_string()));
            ctx.request_repaint();
        });
    }

    fn main_fields(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("share-main-fields").min_col_width(64.0).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label(text("共享屏幕"));
            let selected = self.draft.monitor.as_deref().map_or(text("主机默认屏幕"), |name| {
                self.monitors.iter().find(|monitor| monitor.name == name)
                    .and_then(|monitor| monitor.friendly_name.as_deref()).unwrap_or(name)
            });
            crate::theme::Select::from_id_salt("browser-share-monitor")
                .width(156.0)
                .truncate()
                .selected_text(selected.to_owned())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.draft.monitor, None, text("主机默认屏幕"));
                    for monitor in &self.monitors {
                        let name = monitor.friendly_name.as_deref().unwrap_or(&monitor.name);
                        ui.selectable_value(&mut self.draft.monitor, Some(monitor.name.clone()),
                            format!("{name} · {} × {}", monitor.width, monitor.height));
                    }
                });
            ui.end_row();

            ui.label(text("画质"));
            let preset = self.draft.preset();
            theme::Select::from_id_salt("browser-share-quality")
                .selected_text(preset.map_or(text("自定义"), |p| p.label))
                .show_ui(ui, |ui| {
                    for option in PRESETS {
                        if ui.selectable_label(preset.is_some_and(|p| p.label == option.label), option.label).clicked() {
                            self.draft.set_preset(option);
                        }
                    }
                    if ui.selectable_label(preset.is_none(), text("自定义")).clicked() {
                        self.advanced = true;
                    }
                });
            ui.end_row();

            ui.label(text("有效期"));
            theme::Select::from_id_salt("browser-share-lifetime")
                .selected_text(uu_i18n::format!("{} 分钟", self.draft.minutes))
                .show_ui(ui, |ui| {
                    for minutes in [5, 15, 30, account_client::MAX_BROWSER_SHARE_SECONDS / 60] {
                        ui.selectable_value(&mut self.draft.minutes, minutes, uu_i18n::format!("{} 分钟", minutes));
                    }
                });
            ui.end_row();

            ui.label(text("权限"));
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.draft.control, false, text("仅观看"));
                ui.selectable_value(&mut self.draft.control, true, text("可触控"));
            });
            ui.end_row();
        });
    }

    fn technical_fields(&mut self, ui: &mut egui::Ui) {
        let draft = &mut self.draft;
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut draft.limit_size, text("限制分辨率"));
            if draft.limit_size {
                ui.add(egui::DragValue::new(&mut draft.bounds[0]).range(2..=8192).speed(2));
                ui.label("×");
                ui.add(egui::DragValue::new(&mut draft.bounds[1]).range(2..=8192).speed(2));
            }
            ui.add(egui::DragValue::new(&mut draft.fps).range(5..=120).suffix(" fps"));
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(text("码率"));
            ui.selectable_value(&mut draft.rate, RateMode::Cbr, "CBR");
            ui.selectable_value(&mut draft.rate, RateMode::Vbr, "VBR");
            ui.add(egui::DragValue::new(&mut draft.target).range(64..=100_000).speed(50).suffix(" kbps"));
            if draft.rate == RateMode::Vbr {
                ui.label(text("峰值"));
                ui.add(egui::DragValue::new(&mut draft.peak).range(draft.target..=100_000).speed(50).suffix(" kbps"));
            }
        });
        if ui.add_enabled(self.monitor_job.is_none(), theme::secondary_button(text("刷新屏幕")).small()).clicked() {
            self.refresh_monitors(ui.ctx().clone());
        }
    }

    fn viewer_page(&mut self, ui: &mut egui::Ui) {
        ui.label(text("网页播放器地址"));
        if ui.add(theme::Input::new(&mut self.page).char_limit(1024)
            .desired_width(ui.available_width()).hint_text("https://viewer.example.org/")).changed()
        {
            self.remembered_page = false;
        }
    }

    fn dialog(&mut self, ctx: &egui::Context, name: &str, config: &Config, address: &str, now: u64) -> bool {
        let mut open = true;
        let mut close = false;
        let screen = ctx.screen_rect();
        let width = (screen.width() - 40.0).clamp(200.0, 410.0);
        egui::Window::new(text("分享屏幕"))
            .id(egui::Id::new("eclipse-browser-share"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(width);
                close = self.form(ui, name, config, address, now, (screen.height() - 225.0).max(110.0));
            });
        !open || close
    }

    fn form(&mut self, ui: &mut egui::Ui, name: &str, config: &Config, address: &str, now: u64, fields_height: f32) -> bool {
        ui.weak(name);
        ui.add_space(6.0);
        let busy = self.job.is_some();
        let mut create = false;
        let mut revoke = false;
        let mut dismiss = false;
        if let Some(link) = &self.link {
            let remaining = link.expires_unix.saturating_sub(now);
            ui.strong(uu_i18n::format!("剩余 {} 分 {:02} 秒", remaining / 60, remaining % 60));
            ui.weak(text("把链接发给朋友。首次打开后绑定该浏览器，断开或到期即失效。"));
            ui.add_space(9.0);
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!busy, theme::primary_button(text("复制链接"))).clicked() {
                    ui.ctx().copy_text(link.url.to_string());
                }
                revoke = ui.add_enabled(!busy, theme::secondary_button(text("撤销链接"))).clicked();
                dismiss = ui.add(theme::secondary_button(text("关闭"))).clicked();
            });
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else {
            egui::ScrollArea::vertical()
                .max_height(fields_height)
                .show(ui, |ui| ui.add_enabled_ui(!busy, |ui| {
                    self.main_fields(ui);
                    if self.draft.control {
                        ui.weak(text("访客可使用触屏、键盘和鼠标。"));
                    }
                    if ui.add(theme::secondary_button(text(if self.advanced { "收起高级设置" } else { "高级设置" })).small()).clicked() {
                        self.advanced = !self.advanced;
                    }
                    if self.advanced {
                        self.technical_fields(ui);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(text("有效期"));
                            ui.add(egui::DragValue::new(&mut self.draft.minutes)
                                .range(1..=account_client::MAX_BROWSER_SHARE_SECONDS / 60).suffix(text(" 分钟")));
                        });
                        revoke = ui.add(theme::secondary_button(text("撤销服务器上的链接")).small()).clicked();
                    }
                    if self.advanced || !self.remembered_page {
                        ui.add_space(5.0);
                        self.viewer_page(ui);
                    }
                }));
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                create = ui.add_enabled(!busy && valid_page(&self.page), theme::primary_button(text("创建链接"))).clicked();
                dismiss = ui.add(theme::secondary_button(text("关闭"))).clicked();
            });
        }
        if busy { ui.spinner(); }
        if !self.notice.is_empty() {
            ui.weak(&self.notice);
        }
        if create || revoke {
            self.submit(ui.ctx().clone(), config, address, create);
        }
        dismiss
    }

    fn submit(&mut self, ctx: egui::Context, config: &Config, address: &str, create: bool) {
        let cfg = config.clone();
        let server = address.to_owned();
        let page = self.page.trim().to_owned();
        let profile = self.draft.profile();
        let lifetime = self.draft.minutes * 60;
        let (tx, rx) = mpsc::channel();
        self.job = Some(rx);
        self.notice.clear();
        std::thread::spawn(move || {
            let work = || -> anyhow::Result<Option<BrowserLink>> {
                let service = Store::open(cfg.at("device-trust"))?
                    .read()?
                    .services
                    .into_iter()
                    .find(|s| s.address == server)
                    .ok_or_else(|| anyhow::anyhow!("{}", text("找不到本机的账号网络凭据")))?;
                let rt = runtime()?;
                if create {
                    Ok(Some(rt.block_on(account_client::create_browser_share(
                        &service, &page, lifetime, profile,
                    ))?))
                } else {
                    rt.block_on(account_client::revoke_browser_link(&service, None))?;
                    Ok(None)
                }
            };
            let _ = tx.send(work().map_err(|e| e.to_string()));
            ctx.request_repaint();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_revoke_and_failed_requests_update_the_displayed_link() {
        let mut links = Share::default();
        let (tx, rx) = mpsc::channel();
        let id = "16070835-7c68-4038-8462-3b88850f7a23".parse().unwrap();
        links.job = Some(rx);
        links.poll();
        assert!(links.job.is_some());
        assert!(tx
            .send(Ok(Some(BrowserLink {
                url: String::from("https://viewer.example.test/#fixture").into(),
                id,
                expires_unix: 120,
            })))
            .is_ok());
        links.poll();
        assert_eq!(links.link.as_ref().unwrap().id, id);
        assert!(links.job.is_none());

        let (tx, rx) = mpsc::channel();
        links.job = Some(rx);
        assert!(tx.send(Err(String::from("revocation failed"))).is_ok());
        links.poll();
        assert_eq!(links.notice, "revocation failed");
        assert_eq!(links.link.as_ref().unwrap().id, id);

        let (tx, rx) = mpsc::channel();
        links.job = Some(rx);
        assert!(tx.send(Ok(None)).is_ok());
        links.poll();
        assert!(links.link.is_none());
        assert!(links.job.is_none());

        let (tx, rx) = mpsc::channel();
        links.job = Some(rx);
        drop(tx);
        links.poll();
        assert!(links.job.is_none());
        assert!(!links.notice.is_empty());
    }

    #[test]
    fn expired_link_is_removed_from_the_copy_controls() {
        let mut links = Share { link: Some(BrowserLink {
            url: String::from("https://viewer.example.test/#fixture").into(),
            id: "16070835-7c68-4038-8462-3b88850f7a23".parse().unwrap(), expires_unix: 120,
        }), ..Default::default() };
        links.expire(119);
        assert!(links.link.is_some());
        links.expire(120);
        assert!(links.link.is_none());
    }

    #[test]
    fn preset_preserves_screen_permission_and_lifetime_and_custom_has_no_false_preset() {
        let mut draft = Draft {monitor: Some("DP-2".into()), control: true, minutes: 30, ..Default::default()};
        assert_eq!(draft.preset().unwrap().label, "720p · 30 fps");
        for preset in PRESETS {
            draft.set_preset(preset);
            draft.profile().validate().unwrap();
            assert_eq!(draft.preset().unwrap().label, preset.label);
            assert!(draft.control);
            assert_eq!(draft.monitor.as_deref(), Some("DP-2"));
            assert_eq!(draft.minutes, 30);
        }
        draft.fps = 60;
        assert!(draft.preset().is_none());
    }

    #[test]
    fn remembers_only_safe_viewer_pages() {
        assert!(valid_page(" https://viewer.example.test:4433/ "));
        for value in ["http://viewer.example.test", "https://user@viewer.example.test",
                      "https://viewer.example.test/?secret=x", "https://viewer.example.test/#secret"] {
            assert!(!valid_page(value));
        }
    }
}

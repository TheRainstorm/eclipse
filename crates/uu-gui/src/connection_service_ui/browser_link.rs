//! Local issuance of a single-use browser session with a fixed screen and quality.
use super::{account::runtime, received};
use eframe::egui;
use std::{sync::mpsc, time::{Duration, SystemTime, UNIX_EPOCH}};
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
    server: String,
    expanded: bool,
    page: String,
    link: Option<BrowserLink>,
    job: Option<mpsc::Receiver<Result<Option<BrowserLink>, String>>>,
    notice: String,
    monitors: Vec<CaptureMonitor>,
    monitor_job: Option<mpsc::Receiver<Result<Vec<CaptureMonitor>, String>>>,
    draft: Draft,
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
impl Links {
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
                    self.notice = text(if link.is_some() {
                        "链接已创建。首次打开后绑定该浏览器，断开或到期即失效。"
                    } else {
                        "浏览器链接已撤销"
                    })
                    .into();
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

    fn share_fields(&mut self, ui: &mut egui::Ui) {
        let mut refresh = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(text("共享屏幕"));
            let selected = self.draft.monitor.as_deref().map_or(text("主机默认屏幕"), |name| {
                self.monitors.iter().find(|monitor| monitor.name == name)
                    .and_then(|monitor| monitor.friendly_name.as_deref()).unwrap_or(name)
            });
            crate::theme::Select::from_id_salt("browser-share-monitor")
                .selected_text(selected.to_owned())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.draft.monitor, None, text("主机默认屏幕"));
                    for monitor in &self.monitors {
                        let name = monitor.friendly_name.as_deref().unwrap_or(&monitor.name);
                        ui.selectable_value(&mut self.draft.monitor, Some(monitor.name.clone()),
                            format!("{name} · {} × {}", monitor.width, monitor.height));
                    }
                });
            refresh = ui.add_enabled(self.monitor_job.is_none(),
                egui::Button::new(text("刷新屏幕"))).clicked();
        });
        if refresh { self.refresh_monitors(ui.ctx().clone()); }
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
        ui.horizontal_wrapped(|ui| {
            ui.label(text("有效期"));
            ui.add(egui::DragValue::new(&mut draft.minutes)
                .range(1..=account_client::MAX_BROWSER_SHARE_SECONDS / 60).suffix(text(" 分钟")));
            ui.checkbox(&mut draft.control, text("允许触屏和键鼠控制"));
        });
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, config: Option<&Config>, address: &str) {
        let Some(config) = config else { return };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        self.poll();
        self.expire(now);
        let same_server = self.server == address;
        let open = same_server && self.expanded;
        if ui
            .add_enabled(same_server || self.job.is_none(), egui::Button::new(text(if open {
                "收起浏览器链接"
            } else {
                "浏览器分享链接"
            })))
            .clicked()
        {
            if !same_server {
                *self = Self { server: address.into(), ..Default::default() };
                self.refresh_monitors(ui.ctx().clone());
            }
            self.expanded = !open;
        }
        if self.server != address || !self.expanded {
            return;
        }
        let mut create = false;
        let mut revoke = false;
        ui.label(text("可信 HTTPS 网页客户端地址"));
        ui.add(egui::TextEdit::singleline(&mut self.page).hint_text("https://viewer.example.org/"));
        self.share_fields(ui);
        ui.horizontal_wrapped(|ui| {
            create = ui
                .add_enabled(
                    self.job.is_none() && !self.page.trim().is_empty(),
                    egui::Button::new(text("创建分享链接")),
                )
                .clicked();
            if let Some(link) = &self.link {
                if ui.button(text("复制浏览器链接")).clicked() {
                    ui.ctx().copy_text(link.url.to_string());
                }
                let remaining = link.expires_unix.saturating_sub(now);
                ui.label(uu_i18n::format!("剩余 {} 分 {:02} 秒", remaining / 60, remaining % 60));
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
            revoke = ui
                .add_enabled(
                    self.job.is_none(),
                    egui::Button::new(text("撤销当前浏览器链接")),
                )
                .clicked();
        });
        if !self.notice.is_empty() {
            ui.label(&self.notice);
        }
        if self.job.is_some() {
            ui.spinner();
        }
        if !(create || revoke) {
            return;
        }
        let cfg = config.clone();
        let server = address.to_owned();
        let page = self.page.trim().to_owned();
        let profile = self.draft.profile();
        let lifetime = self.draft.minutes * 60;
        let ctx = ui.ctx().clone();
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
        let mut links = Links::default();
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
        let mut links = Links { link: Some(BrowserLink {
            url: String::from("https://viewer.example.test/#fixture").into(),
            id: "16070835-7c68-4038-8462-3b88850f7a23".parse().unwrap(), expires_unix: 120,
        }), ..Default::default() };
        links.expire(119);
        assert!(links.link.is_some());
        links.expire(120);
        assert!(links.link.is_none());
    }
}

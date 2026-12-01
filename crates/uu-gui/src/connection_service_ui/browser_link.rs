//! Explicit, local-user issuance of single-use view-only links.
use super::{account::runtime, received};
use eframe::egui;
use std::sync::mpsc;
use uu_core::{
    device_book::Store,
    internet::account_client::{self, BrowserLink},
    Config,
};
use uu_i18n::text;

#[derive(Default)]
pub(super) struct Links {
    server: String,
    page: String,
    link: Option<BrowserLink>,
    job: Option<mpsc::Receiver<Result<Option<BrowserLink>, String>>>,
    notice: String,
}
impl Links {
    fn poll(&mut self) {
        if let Some(result) = received(&self.job) {
            self.job = None;
            match result.and_then(|outcome| outcome) {
                Ok(link) => {
                    self.notice = text(if link.is_some() {
                        "链接已创建，请在 2 分钟内领取；首次领取绑定一个浏览器，最多观看至签发后 15 分钟"
                    } else {
                        "浏览器链接已撤销"
                    })
                    .into();
                    self.link = link;
                }
                Err(error) => self.notice = error,
            }
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, config: Option<&Config>, address: &str) {
        let Some(config) = config else { return };
        let open = self.server == address;
        if ui
            .button(text(if open {
                "收起浏览器链接"
            } else {
                "浏览器只读链接"
            }))
            .clicked()
        {
            *self = Self::default();
            if !open {
                self.server = address.into();
            }
        }
        if self.server != address {
            return;
        }
        self.poll();
        let mut create = false;
        let mut revoke = false;
        ui.label(text("可信 HTTPS 网页客户端地址"));
        ui.add(egui::TextEdit::singleline(&mut self.page).hint_text("https://viewer.example.org/"));
        ui.horizontal_wrapped(|ui| {
            create = ui
                .add_enabled(
                    self.job.is_none() && !self.page.trim().is_empty(),
                    egui::Button::new(text("创建 15 分钟只读链接")),
                )
                .clicked();
            if let Some(link) = &self.link {
                if ui.button(text("复制浏览器链接")).clicked() {
                    ui.ctx().copy_text(link.url.to_string());
                }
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
                    Ok(Some(rt.block_on(account_client::create_browser_link(
                        &service, &page, 900,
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
}

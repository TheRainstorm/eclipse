//! The management session and its password live only as long as the dialog.
use super::{account_network::Network, enrollment, received};
use crate::theme;
use eframe::egui;
use std::{path::Path, sync::mpsc};
use uu_core::{
    device_book::Store,
    internet::{
        account_client,
        accounts::{Action, View},
    },
    Config,
};
use uu_i18n::text;
use zeroize::Zeroizing;

#[derive(Clone, Default)]
struct Login {
    origin: String,
    certificate: String,
    email: String,
    password: Zeroizing<String>,
}
impl Login {
    fn ca(&self) -> Option<&Path> {
        let certificate = self.certificate.trim();
        (!certificate.is_empty()).then(|| Path::new(certificate))
    }
}

#[derive(Default)]
pub(super) struct Account {
    login: Login,
    view: Option<View>,
    network: Network,
    guest: bool,
    management_only: bool,
    local_id: Option<String>,
    new_password: Option<Zeroizing<String>>,
    job: Option<mpsc::Receiver<Result<View, String>>>,
    error: String,
}
impl Account {
    pub(super) fn for_service(config: Option<&Config>, address: &str) -> anyhow::Result<Self> {
        let missing = || anyhow::anyhow!("{}", text("找不到本机的账号网络凭据"));
        let service = Store::open(config.ok_or_else(missing)?.at("device-trust"))?
            .read()?
            .services
            .into_iter()
            .find(|s| s.address == address)
            .ok_or_else(missing)?;
        Ok(Self {
            management_only: true,
            login: Login {
                origin: url::Url::parse(address)?.origin().ascii_serialization(),
                certificate: service
                    .certificate
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                email: service.name,
                password: Default::default(),
            },
            ..Default::default()
        })
    }
    pub(super) fn managing(&self) -> bool {
        self.management_only || self.view.is_some()
    }
    fn manage(&mut self, ctx: &egui::Context, action: Action) {
        let login = self.login.clone();
        self.new_password = match &action {
            Action::SetPassword { email, password }
                if email.eq_ignore_ascii_case(login.email.trim()) =>
            {
                Some(Zeroizing::new(password.clone()))
            }
            _ => None,
        };
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = runtime().and_then(|rt| {
                rt.block_on(account_client::manage(
                    login.origin.trim(),
                    login.ca(),
                    login.email.trim(),
                    &login.password,
                    action,
                ))
            });
            let _ = tx.send(result.map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        self.job = Some(rx);
        self.error.clear();
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        joining: bool,
    ) -> Option<mpsc::Receiver<Result<enrollment::Joined, String>>> {
        if let Some(result) = received(&self.job) {
            self.job = None;
            match result.and_then(|r| r) {
                Ok(view) => {
                    if let Some(password) = self.new_password.take() {
                        self.login.password = password;
                    }
                    self.view = Some(view);
                    self.error.clear();
                }
                Err(error) => {
                    self.new_password = None;
                    self.error = error;
                }
            }
        }
        let mut enroll = false;
        let mut request = None;
        let mut logout = false;
        let busy = joining || self.job.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            if let Some(view) = &self.view {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&view.email);
                    ui.weak(&self.login.origin);
                    logout = ui.button(text("退出登录")).clicked();
                });
                ui.separator();
                request = self.network.show(ui, view);
            } else {
                if self.management_only {
                    ui.label(&self.login.origin);
                } else {
                    ui.label(text("服务器地址"));
                    ui.add(
                        theme::Input::new(&mut self.login.origin)
                            .hint_text("wss://")
                            .desired_width(f32::INFINITY),
                    );
                    ui.label(text("服务器 CA 文件（自签名证书）"));
                    ui.add(
                        theme::Input::new(&mut self.login.certificate)
                            .hint_text(text("使用系统信任的证书时留空"))
                            .desired_width(f32::INFINITY),
                    );
                }
                if !self.management_only {
                    ui.horizontal_wrapped(|ui| {
                        theme::tab_value(ui, &mut self.guest, false, text("账号登录"));
                        theme::tab_value(ui, &mut self.guest, true, text("已获设备授权"));
                    });
                }
                ui.label(text(if self.guest {
                    "网络所有者邮箱"
                } else {
                    "账号邮箱"
                }));
                ui.add(theme::Input::new(&mut self.login.email).desired_width(f32::INFINITY));
                if self.guest {
                    if self.local_id.is_none() {
                        if let Some(config) = config {
                            match uu_core::device_trust::TrustStore::open(config.at("device-trust"))
                            {
                                Ok(trust) => {
                                    self.local_id =
                                        Some(trust.card(&uu_core::config::local_device_name()).id())
                                }
                                Err(error) => self.error = error.to_string(),
                            }
                        }
                    }
                    ui.label(text("请将本机设备 ID 提供给网络所有者，批准后即可加入。"));
                    if let Some(id) = &self.local_id {
                        ui.horizontal_wrapped(|ui| {
                            ui.monospace(id);
                            if ui.button(text("复制 ID")).clicked() {
                                ui.ctx().copy_text(id.clone());
                            }
                        });
                    }
                    enroll = ui
                        .add_enabled(
                            config.is_some()
                                && self.local_id.is_some()
                                && !self.login.email.trim().is_empty()
                                && !self.login.origin.trim().is_empty(),
                            theme::primary_button(text("领取设备授权并加入网络")),
                        )
                        .clicked();
                    return;
                }
                ui.label(text("账号密码"));
                ui.add(
                    theme::Input::new(&mut *self.login.password)
                        .password(true)
                        .desired_width(f32::INFINITY),
                );
                let ready = !self.login.origin.trim().is_empty()
                    && !self.login.email.trim().is_empty()
                    && !self.login.password.is_empty();
                ui.horizontal_wrapped(|ui| {
                    if !self.management_only {
                        enroll = ui
                            .add_enabled(
                                ready && config.is_some(),
                                theme::primary_button(text("登录并将本机加入网络")),
                            )
                            .clicked();
                    }
                    if ui
                        .add_enabled(ready, theme::secondary_button(text("登录管理网络")))
                        .clicked()
                    {
                        request = Some(Action::List);
                    }
                });
            }
        });
        if busy {
            ui.spinner();
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        if !self.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
        }
        if logout {
            self.login.password = Default::default();
            self.view = None;
            self.network = Default::default();
            self.error.clear();
        }
        if let Some(action) = request {
            self.manage(ui.ctx(), action);
        }
        if !enroll {
            return None;
        }
        let config = config?.clone();
        let login = self.login.clone();
        let guest = self.guest;
        let (tx, rx) = mpsc::channel();
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let code = runtime()
                .and_then(|rt| {
                    if guest {
                        return rt.block_on(account_client::claim(
                            &config,
                            login.origin.trim(),
                            login.ca(),
                            login.email.trim(),
                        ));
                    }
                    rt.block_on(account_client::enroll(
                        &config,
                        login.origin.trim(),
                        login.ca(),
                        login.email.trim(),
                        &login.password,
                    ))
                })
                .and_then(|enrollment| enrollment.encode())
                .map_err(|e| format!("{e:#}"));
            let result = code.and_then(|code| {
                enrollment::join(&config, &code).map_err(|error| {
                    let retry = if guest {
                        "服务器已登记此设备。修复本机配置后，可在本机重新领取授权。"
                    } else {
                        "服务器已登记此设备。修复本机配置后，可在本机重新登录并加入网络。"
                    };
                    format!("{error}\n{}", text(retry))
                })
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        Some(rx)
    }
}

pub(super) fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

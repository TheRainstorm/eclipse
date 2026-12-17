//! Management authentication is scoped to the dialog. Only a successful,
//! explicitly remembered login may write its password to the system vault.
use super::{account_network::Network, enrollment, received, remembered_login::Remembered};
use crate::theme;
use eframe::egui;
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};
use uu_core::{
    device_book::Store,
    internet::{
        account_client,
        accounts::{Action, View},
        enrollment::ExistingService,
    },
    Config,
};
use uu_i18n::text;
use zeroize::Zeroizing;

#[derive(Clone, Default)]
struct Login {
    origin: String,
    saved_ca: Option<PathBuf>,
    insecure_skip_verify: bool,
    email: String,
    password: Zeroizing<String>,
}
impl Login {
    fn ca(&self) -> Option<&Path> {
        self.saved_ca
            .as_deref()
            .filter(|_| !self.insecure_skip_verify)
    }
}

#[derive(Default)]
pub(super) struct Account {
    login: Login,
    remembered: Remembered,
    view: Option<View>,
    network: Network,
    guest: bool,
    management_only: bool,
    previous: Option<ExistingService>,
    local_id: Option<String>,
    new_password: Option<Zeroizing<String>>,
    job: Option<mpsc::Receiver<Result<Managed, String>>>,
    error: String,
    notice: Option<String>,
}
struct Managed {
    view: View,
    remembered: Option<Result<bool, String>>,
    ownership: Option<OwnershipChange>,
}
enum OwnershipChange {
    Released,
    Transferred { target_email: String },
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
                saved_ca: service.certificate,
                email: service.name,
                insecure_skip_verify: false,
                password: Default::default(),
            },
            ..Default::default()
        })
    }
    pub(super) fn for_login(
        previous: ExistingService,
        origin: String,
        email: String,
        insecure_skip_verify: bool,
    ) -> Self {
        Self {
            login: Login {
                origin,
                email,
                insecure_skip_verify,
                ..Default::default()
            },
            previous: Some(previous),
            ..Default::default()
        }
    }

    pub(super) fn replacing(&self) -> bool {
        self.previous.is_some()
    }

    #[cfg(test)]
    pub(super) fn generated_management(signed_in: bool) -> Self {
        use uu_core::internet::accounts::{AccountView, DeviceView, Role, ZoneView};
        let email = "home@example.test".to_owned();
        let mut account = Self {
            management_only: true,
            login: Login { email: email.clone(), origin: "wss://192.0.2.10:9443".into(), ..Default::default() },
            ..Default::default()
        };
        if signed_in {
            let devices = ["工作站", "笔记本电脑", "客厅主机"].iter().enumerate().map(|(i, name)| DeviceView {
                device: format!("{i:064x}"), name: name.to_string(), zone: "lan".into(),
                email: email.clone(), revoked: false, pending: i == 2,
            }).collect();
            account.view = Some(View {
                email: email.clone(), role: Role::Admin,
                accounts: vec![AccountView { email: email.clone(), role: Role::Admin, enabled: true, permissions: Default::default() }],
                devices, zones:vec![ZoneView { email, zone:"lan".into(), within:true }],
                zone_rules:vec![], grants:vec![],
            });
        }
        account
    }

    pub(super) fn signed_in(&self) -> bool {
        self.view.is_some()
    }
    pub(super) fn managing(&self) -> bool {
        self.management_only || self.view.is_some()
    }
    pub(super) fn busy(&self) -> bool {
        self.job.is_some() || self.remembered.mutating()
    }
    fn manage(&mut self, ctx: &egui::Context, action: Action) {
        let login = self.login.clone();
        let authenticating = self.view.is_none() && matches!(&action, Action::List);
        self.new_password = match &action {
            Action::SetPassword { email, password }
                if email.eq_ignore_ascii_case(login.email.trim()) =>
            {
                Some(Zeroizing::new(password.clone()))
            }
            _ => None,
        };
        let replacing = self.new_password.is_some();
        let replacement = self.new_password.clone();
        let ownership = match &action {
            Action::ReleaseDevice { .. } => Some(OwnershipChange::Released),
            Action::TransferDevice { target_email, .. } => Some(OwnershipChange::Transferred {
                target_email: target_email.clone(),
            }),
            _ => None,
        };
        let remember = if authenticating || replacing {
            self.remembered.save_request()
        } else { None };
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = runtime().and_then(|rt| {
                rt.block_on(account_client::manage_with_verification(
                    login.origin.trim(),
                    login.ca(),
                    login.email.trim(),
                    &login.password,
                    action,
                    !login.insecure_skip_verify,
                ))
            });
            let result = result.map(|view| {
                let remembered = remember.map(|request| {
                    request.authenticated(
                        replacement
                            .as_ref()
                            .map_or(login.password.as_str(), |value| value.as_str()),
                        replacing,
                    )
                });
                Managed {
                    view,
                    remembered,
                    ownership,
                }
            });
            let _ = tx.send(result.map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        self.job = Some(rx);
        self.error.clear();
        self.notice = None;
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
                Ok(Managed {
                    view,
                    remembered,
                    ownership,
                }) => {
                    if let Some(password) = self.new_password.take() {
                        self.login.password = password;
                    }
                    if let Some(result) = remembered {
                        self.remembered.finish_save(result);
                    }
                    self.notice = match ownership {
                        Some(OwnershipChange::Released) => {
                            Some(text("已解除归属。这台设备可用允许入网的账号重新登记。").into())
                        }
                        Some(OwnershipChange::Transferred { target_email }) => {
                            let notice = uu_i18n::format!(
                                "已转移到 {}。请在原设备用「已获设备授权」领取新凭据。",
                                target_email
                            );
                            self.network.select_owner(target_email);
                            Some(notice)
                        }
                        None => None,
                    };
                    self.view = Some(view);
                    self.error.clear();
                }
                Err(error) => {
                    self.new_password = None;
                    self.error = error;
                }
            }
        }
        self.remembered.sync(config, &self.login.origin, &self.login.email,
            self.guest, &mut self.login.password, ui.ctx());
        let mut enroll = false;
        let mut request = None;
        let mut logout = false;
        let busy = joining || self.busy();
        ui.spacing_mut().item_spacing.y = 9.;
        ui.add_enabled_ui(!busy, |ui| {
            if let Some(view) = &self.view {
                let palette = *theme::palette(ui.visuals());
                egui::Frame::none().fill(palette.tint).rounding(12.).inner_margin(14.).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new(&view.email).strong().size(16.).color(palette.text));
                        let role = if matches!(view.role, uu_core::internet::accounts::Role::Admin) {
                            text("管理员")
                        } else { text("成员") };
                        theme::pill(ui, role, theme::Tone::Info);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            logout = ui.add(theme::ghost_button(text("退出登录")).small()).clicked();
                        });
                    });
                    ui.weak(&self.login.origin);
                });
                let security = egui::CollapsingHeader::new(text("登录与安全"))
                    .default_open(self.login.insecure_skip_verify)
                    .show(ui, |ui| {
                        super::certificate_choice(ui, &mut self.login.insecure_skip_verify);
                        self.remembered.show(ui, true, &mut self.login.password);
                    });
                if self.login.insecure_skip_verify && security.body_returned.is_none() {
                    ui.colored_label(palette.danger, text(super::CERTIFICATE_RISK));
                }
                if let Some(notice) = &self.notice {
                    ui.label(notice);
                }
                request = self.network.show(ui, view);
            } else {
                let palette = *theme::palette(ui.visuals());
                egui::Frame::none().fill(palette.tint).rounding(12.).inner_margin(14.).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(24.), egui::Sense::hover());
                        uu_plugin_sdk::ui::icon(ui.painter(), rect, uu_plugin_sdk::ui::Icon::Globe, palette.accent);
                        ui.label(egui::RichText::new(text(if self.management_only {
                            "登录管理网络"
                        } else if self.replacing() { "更换登录账号" } else { "连接 TURN 服务器" })).strong().size(16.));
                    });
                    if self.management_only || self.replacing() {
                        ui.add(egui::Label::new(egui::RichText::new(&self.login.origin).color(palette.muted)).wrap());
                    } else {
                        ui.weak(text("使用服务器地址和账号将本机加入网络。"));
                    }
                });
                if !self.management_only && !self.replacing() {
                    ui.strong(text("服务器地址"));
                    if ui
                        .add(
                            theme::Input::new(&mut self.login.origin)
                                .hint_text("wss://")
                                .desired_width(f32::INFINITY),
                        )
                        .changed()
                    {
                        self.login.insecure_skip_verify = false;
                    }
                }
                super::certificate_choice(ui, &mut self.login.insecure_skip_verify);
                ui.add_space(3.);
                if !self.management_only {
                    ui.horizontal_wrapped(|ui| {
                        theme::tab_value(ui, &mut self.guest, false, text("账号登录"));
                        theme::tab_value(ui, &mut self.guest, true, text("已获设备授权"));
                    });
                    ui.add_space(2.);
                }
                ui.strong(text(if self.guest {
                    "网络所有者邮箱"
                } else {
                    "账号邮箱"
                }));
                ui.add(theme::Input::new(&mut self.login.email).hint_text("name@example.com").desired_width(f32::INFINITY));
                self.remembered.sync(config, &self.login.origin, &self.login.email,
                    self.guest, &mut self.login.password, ui.ctx());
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
                            if ui.add(theme::secondary_button(text("复制 ID"))).clicked() {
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
                ui.strong(text("账号密码"));
                let response = ui.add(
                    theme::Input::new(&mut *self.login.password)
                        .password(true)
                        .desired_width(f32::INFINITY),
                );
                super::clear_password_history(&response);
                if response.changed() {
                    self.remembered.password_edited();
                }
                self.remembered.show(ui, false, &mut self.login.password);
                let ready = !self.login.origin.trim().is_empty()
                    && !self.login.email.trim().is_empty()
                    && !self.login.password.is_empty()
                    && !self.remembered.mutating();
                if self.replacing() {
                    ui.weak(text("更换账号须由原网络所有者先解除或转移本机归属。登录成功后保留现有连接地址。"));
                } else if !self.management_only {
                    ui.weak(text("仅管理网络时，不会更改本机的登录账号。"));
                }
                ui.separator();
                theme::dialog_actions(ui, |ui| {
                    if !self.management_only {
                        enroll = ui
                            .add_enabled(
                                ready && config.is_some(),
                                theme::primary_button(text(if self.replacing() { "登录并更新服务器" } else { "登录并将本机加入网络" })),
                            )
                            .clicked();
                    }
                    if !self.replacing() && ui
                        .add_enabled(ready, if self.management_only {
                            theme::primary_button(text("登录管理网络"))
                        } else { theme::secondary_button(text("登录管理网络")) })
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
            self.remembered.logout(&mut self.login.password);
            self.login.insecure_skip_verify = false;
            self.view = None;
            self.network = Default::default();
            self.error.clear();
            self.notice = None;
        }
        if let Some(action) = request.filter(|_| !self.remembered.mutating()) {
            self.manage(ui.ctx(), action);
        }
        if !enroll {
            return None;
        }
        let config = config?.clone();
        let mut login = self.login.clone();
        let previous = self.previous.clone();
        let guest = self.guest;
        let remember = if guest { None } else { self.remembered.save_request() };
        let (tx, rx) = mpsc::channel();
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let invitation = runtime()
                .and_then(|rt| {
                    if let Some(source) = &previous {
                        // Only the original endpoint can use its configured CA.
                        // Verify the row before requesting a new device registration.
                        let book = Store::open(config.at("device-trust"))?.read()?;
                        let current = source.check(&book, &login.origin)?;
                        if url::Url::parse(&current.address)?.origin() == url::Url::parse(&login.origin)?.origin() {
                            login.saved_ca = current.certificate.clone();
                        }
                    }
                    if guest {
                        return rt.block_on(account_client::claim_with_verification(
                            &config,
                            login.origin.trim(),
                            login.ca(),
                            login.email.trim(),
                            !login.insecure_skip_verify,
                        ));
                    }
                    rt.block_on(account_client::enroll_with_verification(
                        &config,
                        login.origin.trim(),
                        login.ca(),
                        login.email.trim(),
                        &login.password,
                        !login.insecure_skip_verify,
                    ))
                })
                .map_err(|error| {
                    if !guest && error.downcast_ref::<account_client::AccountDenial>()
                        .is_some_and(|denial| denial.code() == "account_request_denied") {
                        format!("{error}\n{}", text("请用「登录管理网络」单独验证账号。如果能登录，这台设备可能已经登记在该服务器的另一个账号下。"))
                    } else {
                        format!("{error:#}")
                    }
                });
            let result = invitation.and_then(|invitation| {
                enrollment::join(&config, &invitation, previous.as_ref()).map_err(|error| {
                    let retry = if guest {
                        "服务器已登记此设备。修复本机配置后，可在本机重新领取授权。"
                    } else {
                        "服务器已登记此设备。修复本机配置后，可在本机重新登录并加入网络。"
                    };
                    format!("{error}\n{}", text(retry))
                })
            }).map(|mut joined| {
                if let Some(request) = remember {
                    if let Err(error) = request.authenticated(&login.password, false) {
                        joined.credential_notice = Some(uu_i18n::format!("未能记住登录凭据：{error}"));
                    }
                }
                joined
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        Some(rx)
    }
}

pub(crate) fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn password_widgets_do_not_retain_undo_history() {
        let context = egui::Context::default();
        let mut password = Zeroizing::new("fixture password".to_owned());
        let _ = context.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let response = ui.add(theme::Input::new(&mut password).password(true));
                let mut state = egui::TextEdit::load_state(ctx, response.id).unwrap();
                let mut history = state.undoer();
                let empty = (egui::text::CCursorRange::default(), String::new());
                history.add_undo(&(egui::text::CCursorRange::default(), "fixture history".into()));
                assert!(history.has_undo(&empty));
                state.set_undoer(history);
                egui::TextEdit::store_state(ctx, response.id, state);
                super::super::clear_password_history(&response);
                let history = egui::TextEdit::load_state(ctx, response.id).unwrap().undoer();
                assert!(!history.has_undo(&empty) && !history.has_redo(&empty) && !history.is_in_flux());
            });
        });
    }
    #[test]
    fn management_login_starts_strict_even_when_the_device_entrance_skips_verification() {
        let root = std::env::temp_dir().join(format!("eclipse-account-ui-{}", uuid::Uuid::new_v4()));
        let config = Config { data_dir: root.join("data"), state_dir: root.join("state"), signaling_host: String::new() };
        let store = Store::open(config.at("device-trust")).unwrap();
        let service = uu_core::device_book::Service {
            id: uuid::Uuid::new_v4().to_string(),
            name: "owner@example.test".into(),
            address: format!("wss://signal.example:9443/v1/signal?account={}", "11".repeat(32)),
            insecure_skip_verify: false,
            token_file: config.at("device-trust/generated-token.json"),
            certificate: None, host_enabled: true, published_name: "11".repeat(32),
        };
        store.save_service(service.clone()).unwrap();
        store.set_temporary_verification(&service.id, true).unwrap();
        let mut first = Account::for_service(Some(&config), &service.address).unwrap();
        assert!(!first.login.insecure_skip_verify && first.login.password.is_empty());
        first.login.insecure_skip_verify = true;
        let second = Account::for_service(Some(&config), &service.address).unwrap();
        assert!(!second.login.insecure_skip_verify && second.login.password.is_empty());
        assert!(store.read().unwrap().services[0].insecure_skip_verify);
        std::fs::remove_dir_all(root).unwrap();
    }
}

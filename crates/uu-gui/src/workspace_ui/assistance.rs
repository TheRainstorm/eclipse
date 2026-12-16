//! Remember the destination, not the short-lived permission to use it.
use crate::{
    sessions::{ConnectionTarget, StreamTarget},
    theme,
};
use anyhow::{ensure, Context, Result};
use eframe::egui;
use uu_core::{
    client_settings::ClientSettings,
    device_book::{Destination, Launch, LaunchConfig, Service, Store},
    internet::{account_client, assistance_code},
    Config,
};
use uu_i18n::text;
use zeroize::Zeroizing;

pub(super) struct Prompt {
    profile: String,
    destination: Destination,
    server: String,
    name: String,
    config: LaunchConfig,
    password: Zeroizing<String>,
    error: String,
    focus: bool,
    request: Request,
}

pub(super) enum Response {
    Wait,
    Submit,
    Cancel,
}

impl Prompt {
    pub(super) fn new(launch: Launch, config: LaunchConfig) -> Result<Self> {
        let server = launch.service.context(text("请选择服务器"))?.address;
        Ok(Self {
            profile: launch.profile,
            destination: launch.route.destination,
            server,
            name: launch.name,
            config,
            password: Default::default(),
            error: String::new(),
            focus: true,
            request: Default::default(),
        })
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, services: &[Service]) -> Response {
        let mut open = true;
        let mut action = Response::Wait;
        crate::ui::back::window(ctx, "saved-assistance", text("远程协助"), &mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.)
            .default_pos(ctx.screen_rect().center() - egui::vec2(190., 100.))
            .show(ctx, |ui| {
                ui.strong(&self.name);
                if let Destination::Assistance { device, .. } = &self.destination {
                    ui.monospace(assistance_code::display_id(device));
                    if let Some((id, password)) = pasted(ui, false) {
                        if id == *device {
                            self.password = password;
                            self.error.clear();
                        } else {
                            self.password = Default::default();
                            self.error = text("粘贴的协助 ID 与当前设备不一致").into();
                        }
                    }
                    if self.password.is_empty() {
                        self.request.show(
                            ui,
                            services.iter().find(|s| s.address == self.server),
                            device,
                        );
                    }
                }
                ui.weak(text("请输入对方当前的临时密码。"));
                let input = password_field(ui, &mut self.password);
                if std::mem::take(&mut self.focus) {
                    input.request_focus();
                }
                if !self.error.is_empty() {
                    ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
                }
                let ready = uu_core::internet::assistance_code::is_password(&self.password);
                ui.horizontal(|ui| {
                    let submit = ui
                        .add_enabled(ready, theme::primary_button(text("开始远程协助")))
                        .clicked();
                    let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ready && (submit || enter) {
                        action = Response::Submit;
                    }
                    if ui.button(text("取消")).clicked() {
                        action = Response::Cancel;
                    }
                });
            });
        if !open {
            Response::Cancel
        } else {
            action
        }
    }

    pub(super) fn prepare(
        &self,
        store: &Store,
        config: &Config,
        defaults: &ClientSettings,
    ) -> Result<StreamTarget> {
        // Re-read the saved target, TLS choice and selected preference. Never
        // use an entered password on a destination changed by another window.
        let launch = store.launch_with_config(&self.profile, &self.config)?;
        ensure!(
            launch.route.destination.same_target(&self.destination),
            "{}",
            text("保存的协助设备已更改，请重新打开。")
        );
        let Destination::Assistance { device, .. } = &launch.route.destination else {
            anyhow::bail!("{}", text("保存的协助设备已更改，请重新打开。"));
        };
        let service = launch.service.as_ref().context(text("请选择服务器"))?;
        ensure!(
            service.address == self.server,
            "{}",
            text("保存的协助设备已更改，请重新打开。")
        );
        let client = launch.client.or_else(|| Some(defaults.clone()));
        prepare(
            config,
            service,
            device,
            &self.password,
            &launch.name,
            client,
            launch.expected_peer,
        )
    }

    pub(super) fn failed(&mut self, error: String) {
        self.error = error;
    }
}

pub(super) fn prepare(
    config: &Config,
    service: &Service,
    device: &str,
    password: &str,
    name: &str,
    client: Option<ClientSettings>,
    expected_peer: Option<String>,
) -> Result<StreamTarget> {
    let path = account_client::prepare_assist_target(
        config,
        service,
        device,
        password,
        client,
        expected_peer,
    )?;
    let alias = if name.trim().is_empty() {
        text("远程协助")
    } else {
        name.trim()
    };
    Ok(StreamTarget {
        connection: ConnectionTarget::NativeInternet(path),
        alias: alias.into(),
        view_only: false,
    })
}

pub(super) fn password_field(ui: &mut egui::Ui, password: &mut String) -> egui::Response {
    let response = ui.add(
        theme::Input::new(password)
            .id(password_id(ui))
            .char_limit(32)
            .password(true)
            .hint_text(text("8 位字母和数字"))
            .desired_width(f32::INFINITY),
    );
    crate::connection_service_ui::clear_password_history(&response);
    response
}

/// UI state for one explicitly requested notice. Never send while typing or
/// reuse a result after switching the server or the selected destination.
#[derive(Default)]
pub(super) struct Request {
    target: Option<(String, String)>,
    pending: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    sent: Option<std::time::Instant>,
    error: String,
}

impl Request {
    pub(super) fn show(&mut self, ui: &mut egui::Ui, service: Option<&Service>, device: &str) {
        use std::time::{Duration, Instant};
        let target = service
            .zip(assistance_code::target(device))
            .map(|(s, id)| (s.address.clone(), id));
        if target != self.target {
            *self = Self {
                target,
                ..Self::default()
            };
        }
        if let Some(result) = crate::connection_service_ui::received(&self.pending) {
            self.pending = None;
            match result.and_then(|r| r) {
                Ok(()) => self.sent = Some(Instant::now()),
                Err(error) => self.error = error,
            }
        }
        let backoff = self
            .sent
            .map_or(0, |at| 30_u64.saturating_sub(at.elapsed().as_secs()));
        if backoff > 0 {
            ui.weak(uu_i18n::format!(
                "已发出提醒，请向对方索取临时密码。{} 秒后可重发",
                backoff
            ));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else if self.pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak(text("正在发送协助提醒…"));
            });
        } else if ui
            .add_enabled(
                self.target.is_some(),
                theme::secondary_button(text("请求对方显示密码")),
            )
            .clicked()
        {
            let Some((service, (_, id))) = service.cloned().zip(self.target.clone()) else {
                return;
            };
            let ctx = ui.ctx().clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.pending = Some(rx);
            self.error.clear();
            std::thread::spawn(move || {
                let send = || -> Result<()> {
                    crate::connection_service_ui::runtime()?.block_on(async {
                        tokio::time::timeout(
                            Duration::from_secs(12),
                            account_client::request_assistance(&service, &id),
                        )
                        .await
                        .context(text("发送协助提醒超时"))?
                    })
                };
                let _ = tx.send(send().map_err(|e| e.to_string()));
                ctx.request_repaint();
            });
        }
        if !self.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
        }
    }
}

fn locator_id(ui: &egui::Ui) -> egui::Id {
    ui.make_persistent_id("assist-id")
}
fn password_id(ui: &egui::Ui) -> egui::Id {
    ui.make_persistent_id("assist-password")
}

/// Consume a combined paste before a non-secret text edit can retain the
/// password in its visible value or its undo history.
fn pasted(ui: &egui::Ui, editing_id: bool) -> Option<(String, Zeroizing<String>)> {
    let focus = ui.memory(|m| m.focused())?;
    let id_field = editing_id && focus == locator_id(ui);
    if !id_field && focus != password_id(ui) {
        return None;
    }
    let mut result = None;
    ui.input_mut(|i| {
        i.events.retain_mut(|event| {
            let egui::Event::Paste(value) = event else {
                return true;
            };
            let parsed =
                value
                    .trim()
                    .rsplit_once(char::is_whitespace)
                    .and_then(|(id, password)| {
                        let id = assistance_code::target(id)?;
                        assistance_code::is_password(password)
                            .then(|| (id, Zeroizing::new(password.to_ascii_uppercase())))
                    });
            if let Some(pair) = parsed {
                result = Some(pair);
                zeroize::Zeroize::zeroize(value);
                return false;
            }
            if id_field
                && !value
                    .trim()
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b' ')
            {
                zeroize::Zeroize::zeroize(value);
                return false;
            }
            true
        })
    });
    result
}

pub(super) fn destination_fields(ui: &mut egui::Ui, editor: &mut super::DeviceEditor) {
    if let Some((id, password)) = pasted(ui, true) {
        editor.assist_id = assistance_code::display_id(&id);
        editor.assist_password = password;
        editor.error.clear();
    }
    ui.label(text("对方的协助 ID"));
    let input = ui.add(
        theme::Input::new(&mut editor.assist_id)
            .id(locator_id(ui))
            .char_limit(16)
            .desired_width(f32::INFINITY)
            .hint_text(text("9 位协助 ID，例如 123 456 789")),
    );
    if input.changed() {
        editor.assist_password = Default::default();
    }
    if let Some(id) = assistance_code::target(&editor.assist_id) {
        editor.assist_id = assistance_code::display_id(&id);
    }
    ui.label(text("临时密码"));
    password_field(ui, &mut editor.assist_password);
}

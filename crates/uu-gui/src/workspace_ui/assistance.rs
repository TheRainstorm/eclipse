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
    internet::account_client,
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
        })
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) -> Response {
        let mut open = true;
        let mut action = Response::Wait;
        egui::Window::new(text("远程协助"))
            .id(egui::Id::new("saved-assistance"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.)
            .default_pos(ctx.screen_rect().center() - egui::vec2(190., 100.))
            .show(ctx, |ui| {
                ui.strong(&self.name);
                ui.weak(text("请输入对方当前的临时密码。"));
                let input = password_field(ui, &mut self.password);
                if std::mem::take(&mut self.focus) {
                    input.request_focus();
                }
                if !self.error.is_empty() {
                    ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
                }
                let ready = !self.password.trim().is_empty();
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
        if !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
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
    let path =
        account_client::prepare_assist_target(config, service, device, password, client, expected_peer)?;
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
            .password(true)
            .hint_text(text("粘贴临时密码"))
            .desired_width(f32::INFINITY),
    );
    crate::connection_service_ui::clear_password_history(&response);
    response
}

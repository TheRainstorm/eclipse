//! A centered, responsive device page. Identity details stay secondary to
//! connecting, choosing a route, and editing the current streaming profile.
use super::{card, muted, theme, Action, DeviceView, Profile, Workspace};
use crate::device_login_secret::{self, UnlockPrefs};
use eframe::egui::{self, RichText};
use std::sync::mpsc;
use zeroize::Zeroizing;

#[derive(Clone)]
pub(super) struct NameEdit {
    profile: String,
    expected: String,
    value: String,
    focus: bool,
    error: String,
}

enum WindowsLoginOutcome {
    Saved(UnlockPrefs),
    Forgotten,
}

#[derive(Default)]
pub(super) struct WindowsLoginUi {
    device_id: String,
    password: Zeroizing<String>,
    show_password: bool,
    prefs: UnlockPrefs,
    saved: bool,
    job: Option<(u64, mpsc::Receiver<Result<WindowsLoginOutcome, String>>)>,
    serial: u64,
    error: String,
    notice: String,
}

impl WindowsLoginUi {
    pub(super) fn clear_draft(&mut self) {
        if !self.password.is_empty() {
            self.password = Zeroizing::new(String::new());
        }
        self.show_password = false;
    }

    fn sync(&mut self, config: Option<&uu_core::Config>, device_id: &str, ctx: &egui::Context) {
        if self.device_id != device_id {
            self.device_id = device_id.to_owned();
            self.password = Zeroizing::new(String::new());
            self.show_password = false;
            self.serial = self.serial.wrapping_add(1);
            self.job = None;
            self.error.clear();
            self.notice.clear();
            match config.and_then(|cfg| device_login_secret::prefs(cfg, device_id)) {
                Some(prefs) => {
                    self.saved = true;
                    self.prefs = prefs;
                }
                None => {
                    self.saved = false;
                    self.prefs = UnlockPrefs::default();
                }
            }
        }
        if let Some((serial, rx)) = self.job.as_ref() {
            match rx.try_recv() {
                Ok(result) => {
                    let serial = *serial;
                    self.job = None;
                    if serial != self.serial {
                        return;
                    }
                    match result {
                        Ok(WindowsLoginOutcome::Saved(prefs)) => {
                            self.saved = true;
                            self.prefs = prefs;
                            self.password = Zeroizing::new(String::new());
                            self.show_password = false;
                            self.error.clear();
                            self.notice = uu_i18n::text("Windows 登录密码设置已保存到系统凭据库").into();
                        }
                        Ok(WindowsLoginOutcome::Forgotten) => {
                            self.saved = false;
                            self.prefs = UnlockPrefs::default();
                            self.password = Zeroizing::new(String::new());
                            self.show_password = false;
                            self.error.clear();
                            self.notice = uu_i18n::text("已从系统凭据库清除此设备的 Windows 登录密码").into();
                        }
                        Err(error) => {
                            self.notice.clear();
                            self.error = error;
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.job = None;
                    self.notice.clear();
                    self.error = uu_i18n::text("系统凭据库操作未返回结果，请重试。").into();
                }
            }
        }
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        work: impl FnOnce() -> Result<WindowsLoginOutcome, String> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let serial = self.serial;
        self.error.clear();
        self.notice.clear();
        std::thread::spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
        self.job = Some((serial, rx));
    }
}

impl Workspace {
    pub(super) fn device_details(&mut self, ui: &mut egui::Ui, id: &str, actions: &mut Vec<Action>) {
        let profile = match self.book.device(id).cloned() {
            Ok(profile) => profile,
            Err(error) => {
                self.feedback
                    .error(super::super::ui_feedback::Scope::Devices, error.to_string());
                self.route.device = DeviceView::List;
                return;
            }
        };
        self.statistics.poll(
            self.service_config
                .as_ref()
                .map(|config| config.at("stream-statistics.json")),
            ui.ctx(),
        );
        let width = ui.available_width().min(1160.);
        let inset = ((ui.available_width() - width) * 0.5).max(0.);
        egui::Frame::none()
            .inner_margin(egui::Margin::symmetric(inset, 0.))
            .show(ui, |ui| {
                ui.set_width(width);
                self.feedback
                    .show(ui, super::super::ui_feedback::Scope::DeviceDetails(id.to_owned()));
                card(ui, |ui| {
                    let width = ui.available_width();
                    let thumbnail = (width * 0.30).clamp(162., 270.);
                    let gap = if width >= 700. { 24. } else { 16. };
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.vertical(|ui| {
                            ui.set_width(thumbnail);
                            self.device_picture(ui, &profile, thumbnail);
                            if let Some(preview) = &profile.preview {
                                let mut pinned = preview.pinned;
                                let toggle = ui
                                    .add_enabled_ui(self.store.is_some(), |ui| {
                                        theme::compact_switch(ui, &mut pinned, uu_i18n::text("固定当前截图"))
                                    })
                                    .inner;
                                if toggle
                                    .on_hover_text(uu_i18n::text(
                                        "固定后保留这张截图；取消固定后，下次串流结束时自动更新",
                                    ))
                                    .changed()
                                {
                                    if let Some(store) = &self.store {
                                        if let Err(error) = store.pin_preview(&profile.id, &preview.id, pinned) {
                                            self.feedback.error(
                                                self.device_scope(),
                                                uu_i18n::format!("无法保存截图设置：{error:#}"),
                                            );
                                        }
                                        self.refresh();
                                    }
                                }
                            }
                        });
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.;
                            ui.set_width((width - thumbnail - gap).max(1.));
                            self.device_summary(ui, &profile, actions);
                        });
                    });
                });
                if width >= 860. {
                    let gap = 18.;
                    let left = (width - gap) * 0.52;
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for (size, routes) in [(left, true), (width - left - gap, false)] {
                            ui.allocate_ui_with_layout(
                                egui::vec2(size, 0.),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 8.;
                                    ui.set_width(size);
                                    card(ui, |ui| {
                                        ui.set_min_height(124.);
                                        if routes {
                                            self.device_routes(ui, &profile);
                                        } else {
                                            self.device_config_summary(ui, &profile);
                                        }
                                    });
                                },
                            );
                        }
                    });
                } else {
                    card(ui, |ui| self.device_routes(ui, &profile));
                    card(ui, |ui| self.device_config_summary(ui, &profile));
                }
                if let Some(config) = &self.service_config {
                    card(ui, |ui| self.reports.show(ui, config, &self.book, Some(&profile.id)));
                }
                card(ui, |ui| {
                    ui.push_id(("device-options", &profile.id), |ui| {
                        if !profile.is_assistance() {
                            self.windows_login.sync(self.service_config.as_ref(), &profile.id, ui.ctx());
                            egui::CollapsingHeader::new(uu_i18n::text("Windows 自动登录密码"))
                                .id_salt("windows-login")
                                .default_open(self.windows_login.saved)
                                .show(ui, |ui| self.device_windows_login(ui, &profile));
                            ui.separator();
                        }
                        egui::CollapsingHeader::new(uu_i18n::text("端口转发规则"))
                            .id_salt("forwarding")
                            .default_open(!profile.forward_rules.is_empty())
                            .show(ui, |ui| self.device_port_forwarding(ui, &profile));
                        ui.separator();
                        ui.collapsing(uu_i18n::text("设备身份与配对详情"), |ui| {
                            if let Some(peer) = &profile.peer {
                                muted(ui, uu_i18n::text("设备公钥指纹"));
                                ui.add(egui::Label::new(RichText::new(peer).monospace()).wrap());
                                if ui
                                    .add(theme::secondary_button(uu_i18n::text("复制指纹")).small())
                                    .clicked()
                                {
                                    ui.ctx().copy_text(peer.clone());
                                }
                            } else if profile.is_assistance() {
                                ui.weak(uu_i18n::text("远程协助使用临时密码，不会建立永久配对。"));
                            } else {
                                ui.weak(uu_i18n::text("首次连接时，被控端输入控制端显示的短码即可保存授权。"));
                            }
                        });
                    })
                    .inner
                });
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(theme::danger_button(uu_i18n::text("移除此设备…"))).clicked() {
                            self.confirm_device_removal(&profile);
                        }
                    });
                });
            });
    }

    fn device_summary(&mut self, ui: &mut egui::Ui, profile: &Profile, actions: &mut Vec<Action>) {
        if self
            .device_name_edit
            .as_ref()
            .is_some_and(|edit| edit.profile != profile.id)
        {
            self.device_name_edit = None;
        }
        let p = theme::palette(ui.visuals());
        if self.device_name_edit.is_none() {
            ui.horizontal(|ui| {
                let rename = uu_i18n::text("改名");
                let action = ui.painter().layout_no_wrap(rename.into(), egui::TextStyle::Button.resolve(ui.style()), p.text);
                let available = (ui.available_width() - action.size().x - 26. - ui.spacing().item_spacing.x).max(60.);
                ui.allocate_ui_with_layout(
                    egui::vec2(available, 32.),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(available);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&profile.name)
                                    .font(theme::bold_font(ui, if available < 280. { 20. } else { 22. }))
                                    .color(p.text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&profile.name);
                    },
                );
                if ui
                    .add_enabled(self.store.is_some(), theme::ghost_button(rename).small())
                    .clicked()
                {
                    self.device_name_edit = Some(NameEdit {
                        profile: profile.id.clone(),
                        expected: profile.name.clone(),
                        value: profile.name.clone(),
                        focus: true,
                        error: String::new(),
                    });
                }
            });
        } else if let Some(mut edit) = self.device_name_edit.take() {
            let mut save = false;
            let mut cancel = false;
            ui.push_id(("rename-device", &profile.id), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let width = ui.available_width().min(280.);
                    let input = theme::text_input(ui, &mut edit.value, uu_i18n::text("设备名称"), width);
                    if std::mem::take(&mut edit.focus) {
                        input.request_focus();
                    }
                    let ready = !edit.value.trim().is_empty();
                    save = ui
                        .add_enabled(ready, theme::primary_button(uu_i18n::text("保存名称")).small())
                        .clicked()
                        || (ready
                            && (input.has_focus() || input.lost_focus())
                            && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                    cancel = ui.add(theme::ghost_button(uu_i18n::text("取消")).small()).clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape));
                });
                if !edit.error.is_empty() {
                    ui.colored_label(theme::palette(ui.visuals()).danger, &edit.error);
                }
            });
            if !cancel {
                if save {
                    let result = self
                        .store
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("设备配置不可用")))
                        .and_then(|store| store.rename_device(&edit.profile, &edit.expected, &edit.value));
                    match result {
                        Ok(()) => self.refresh(),
                        Err(error) => {
                            edit.error = error.to_string();
                            self.device_name_edit = Some(edit);
                        }
                    }
                } else {
                    self.device_name_edit = Some(edit);
                }
            }
        }
        let (label, tone) = if profile.is_assistance() {
            ("每次连接需要临时密码", theme::Tone::Info)
        } else if profile.peer.is_some() {
            ("已完成设备配对", theme::Tone::Success)
        } else {
            ("首次连接需要配对", theme::Tone::Neutral)
        };
        ui.horizontal_wrapped(|ui| {
            theme::pill(ui, uu_i18n::text(label), tone);
            muted(ui, super::last_connection(profile.last_connected));
        });
        muted(ui, uu_i18n::format!("累计串流时长：{}", self.statistics.device_time(&profile.id)));
        ui.add_space(4.);
        let route = profile.route().ok().filter(|route| self.route_visible(route));
        ui.horizontal_wrapped(|ui| {
            let connect = theme::primary_button(uu_i18n::text("连接此设备")).min_size(egui::vec2(128., 36.));
            if ui
                .add_enabled(route.is_some(), connect)
                .on_disabled_hover_text(uu_i18n::text("请选择可用连接方式"))
                .clicked()
            {
                actions.push(Action::Open(profile.id.clone(), super::LaunchConfig::Selected));
            }
            if cfg!(windows)
                && route.is_some_and(|route| crate::sessions::supports_clone(&route.destination))
                && ui
                    .add(theme::secondary_button(uu_i18n::text("克隆远端多屏幕")))
                    .on_hover_text(crate::stream_tabs_ui::clone_displays_hint())
                    .clicked()
            {
                actions.push(Action::CloneLocalDisplays(profile.id.clone()));
            }
        });
        if route.is_some_and(|r| !matches!(r.destination, uu_core::device_book::Destination::Plugin { .. })) {
            muted(ui, uu_i18n::text("连接后可将文件拖入串流窗口发送。"));
        }
    }

    fn device_routes(&mut self, ui: &mut egui::Ui, profile: &Profile) {
        ui.horizontal(|ui| {
            theme::section_title(ui, uu_i18n::text("连接方式"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(theme::secondary_button(uu_i18n::text("添加地址")).small())
                    .clicked()
                {
                    self.new_device(Some(profile.id.clone()), None);
                }
            });
        });
        ui.add_space(8.);
        let routes: Vec<_> = profile
            .routes
            .iter()
            .filter(|route| self.route_visible(route))
            .collect();
        if routes.is_empty() {
            ui.weak(uu_i18n::text("请选择可用连接方式"));
        }
        for (index, &route) in routes.iter().enumerate() {
            ui.push_id(&route.id, |ui| {
                ui.horizontal(|ui| {
                    let label = self.route_label(route);
                    let text_width = (ui.available_width() - 28. - ui.spacing().item_spacing.x).max(60.);
                    let choose = ui
                        .allocate_ui_with_layout(
                            egui::vec2(text_width, 34.),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(text_width);
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                let mut job = egui::text::LayoutJob::simple(
                                    label.clone(), egui::TextStyle::Button.resolve(ui.style()), ui.visuals().text_color(),
                                    (text_width - 46.).max(1.),
                                );
                                job.wrap.max_rows = 2;
                                theme::menu_row(ui, profile.selected_route == route.id, ui.painter().layout_job(job))
                                    .on_hover_text(&label)
                                    .clicked()
                            },
                        )
                        .inner;
                    if choose {
                        if let Some(store) = &self.store {
                            if let Err(error) = store.select_route(&profile.id, &route.id) {
                                self.feedback.error(
                                    self.device_scope(),
                                    uu_i18n::format!("无法保存连接方式：{e:#}", e = error),
                                );
                            }
                        }
                        self.refresh();
                    }
                    uu_plugin_sdk::ui::icon_menu(ui, uu_plugin_sdk::ui::Icon::More, uu_i18n::text("更多"), |ui| {
                        if theme::menu_action(ui, true, uu_i18n::text("编辑")).clicked() {
                            self.new_device(Some(profile.id.clone()), Some(route.id.clone()));
                            ui.close_menu();
                        }
                        if routes.len() > 1 {
                            for (label, neighbor) in [
                                (uu_i18n::text("上移"), index.checked_sub(1).and_then(|i| routes.get(i))),
                                (uu_i18n::text("下移"), routes.get(index + 1)),
                            ] {
                                if theme::menu_action(ui, neighbor.is_some() && self.store.is_some(), label).clicked() {
                                    if let (Some(store), Some(other)) = (&self.store, neighbor) {
                                        if let Err(error) = store.swap_routes(&profile.id, &route.id, &other.id) {
                                            self.feedback.error(self.device_scope(),
                                                uu_i18n::format!("无法保存连接方式：{e:#}", e = error));
                                        }
                                        self.refresh();
                                    }
                                    ui.close_menu();
                                }
                            }
                        }
                        if theme::menu_action(ui, profile.routes.len() > 1, uu_i18n::text("移除")).clicked() {
                            let mut updated = profile.clone();
                            updated.routes.retain(|item| item.id != route.id);
                            if updated.selected_route == route.id {
                                updated.selected_route = updated.routes[0].id.clone();
                            }
                            if let Some(store) = &self.store {
                                match store.save_device(updated) {
                                    Ok(()) => self.refresh(),
                                    Err(error) => self
                                        .feedback
                                        .error(self.device_scope(), uu_i18n::format!("无法移除地址：{e}", e = error)),
                                }
                            }
                            ui.close_menu();
                        }
                    });
                });
            });
        }
    }

    fn device_port_forwarding(&mut self, ui: &mut egui::Ui, profile: &Profile) {
        let palette = *theme::palette(ui.visuals());
        muted(
            ui,
            uu_i18n::text("本地 127.0.0.1 → 远端设备 · 勾选「自动开启」后打开软件即在后台自动建连，无需打开串流画面"),
        );
        let tunnel_status = self
            .port_forward_daemon
            .as_ref()
            .and_then(|d| d.status(&profile.id));
        if let Some(status) = &tunnel_status {
            use uu_core::port_forward::daemon::TunnelState;
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let (dot_color, label) = match &status.state {
                    TunnelState::Connected => {
                        let active = status.rules.iter().filter(|r| r.active).count();
                        (
                            palette.success,
                            uu_i18n::format!("后台隧道已连接 · {active} 条规则运行中"),
                        )
                    }
                    TunnelState::Connecting => {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(300));
                        (palette.accent, uu_i18n::text("后台隧道正在连接…").to_owned())
                    }
                    TunnelState::Waiting {
                        message,
                        retry_in_secs,
                    } => {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(800));
                        (
                            palette.warning,
                            uu_i18n::format!(
                                "后台隧道等待重连（{retry_in_secs}s）：{message}"
                            ),
                        )
                    }
                };
                let (dot_rect, _) =
                    ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 4.0, dot_color);
                ui.colored_label(dot_color, label);
                if matches!(status.state, TunnelState::Waiting { .. }) {
                    if ui
                        .add(theme::secondary_button(uu_i18n::text("立即重连")).small())
                        .clicked()
                    {
                        if let Some(daemon) = &self.port_forward_daemon {
                            daemon.reconnect(&profile.id);
                        }
                    }
                }
            });
            ui.add_space(4.0);
        }
        if profile.forward_rules.is_empty() {
            ui.weak(uu_i18n::text(
                "尚未配置端口转发规则。添加规则并勾选「自动开启」后，打开 Eclipse 即可在后台自动建立加密隧道。",
            ));
        } else {
            for rule in &profile.forward_rules {
                let live = tunnel_status
                    .as_ref()
                    .and_then(|s| s.rules.iter().find(|r| r.rule.id == rule.id));
                ui.push_id(&rule.id, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(rule.display_name());
                        muted(
                            ui,
                            uu_i18n::format!("127.0.0.1:{} → 远端:{}", rule.local_port, rule.remote_port),
                        );
                        if let Some(live) = live {
                            if let Some(err) = &live.error {
                                ui.colored_label(palette.danger, err);
                            } else if live.active {
                                let tx = super::super::transfer_ui::format_bytes(live.bytes_tx);
                                let rx = super::super::transfer_ui::format_bytes(live.bytes_rx);
                                ui.colored_label(
                                    palette.success,
                                    uu_i18n::format!(
                                        "{} 连接 · ↑{tx} ↓{rx}",
                                        live.active_connections
                                    ),
                                );
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    self.store.is_some(),
                                    theme::secondary_button(uu_i18n::text("删除")).small(),
                                )
                                .clicked()
                            {
                                if let Some(store) = &self.store {
                                    if let Err(err) = store.remove_forward_rule(&profile.id, &rule.id) {
                                        self.feedback.error(
                                            self.device_scope(),
                                            uu_i18n::format!("无法删除端口转发规则：{err:#}"),
                                        );
                                    } else {
                                        self.refresh();
                                    }
                                }
                            }
                            let mut auto = rule.auto_start;
                            if ui
                                .add_enabled_ui(self.store.is_some(), |ui| {
                                    theme::switch(ui, &mut auto, uu_i18n::text("自动开启"))
                                })
                                .inner
                                .changed()
                            {
                                if let Some(store) = &self.store {
                                    if let Err(err) = store.set_forward_rule_auto_start(&profile.id, &rule.id, auto) {
                                        self.feedback.error(
                                            self.device_scope(),
                                            uu_i18n::format!("无法更新自动开启设置：{err:#}"),
                                        );
                                    } else {
                                        self.refresh();
                                    }
                                }
                            }
                        });
                    });
                });
            }
        }
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_sized(
                [130.0, 28.0],
                theme::Input::new(&mut self.forward_draft.name).hint_text(uu_i18n::text("规则名称（如 Web）")),
            );
            ui.add_sized(
                [88.0, 28.0],
                theme::Input::new(&mut self.forward_draft.local_port).hint_text(uu_i18n::text("本地端口")),
            );
            ui.label("→");
            ui.add_sized(
                [88.0, 28.0],
                theme::Input::new(&mut self.forward_draft.remote_port).hint_text(uu_i18n::text("远端端口")),
            );
            theme::switch(ui, &mut self.forward_draft.auto_start, uu_i18n::text("自动开启"));
            if ui
                .add_enabled(
                    self.store.is_some(),
                    theme::primary_button(uu_i18n::text("添加规则")).small(),
                )
                .clicked()
            {
                match self.forward_draft.build_rule() {
                    Ok(rule) => {
                        if let Some(store) = &self.store {
                            match store.save_forward_rule(&profile.id, rule) {
                                Ok(()) => {
                                    self.forward_draft.clear();
                                    self.refresh();
                                }
                                Err(err) => {
                                    self.forward_draft.error = err.to_string();
                                }
                            }
                        }
                    }
                    Err(msg) => {
                        self.forward_draft.error = msg;
                    }
                }
            }
        });
        if !self.forward_draft.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.forward_draft.error);
        }
    }

    fn device_windows_login(&mut self, ui: &mut egui::Ui, profile: &Profile) {
        let palette = *theme::palette(ui.visuals());
        let busy = self.windows_login.job.is_some();
        let has_config = self.service_config.is_some();
        ui.horizontal_wrapped(|ui| {
            let (status_label, tone) = if self.windows_login.saved {
                ("已保存在系统凭据库", theme::Tone::Success)
            } else {
                ("未设置", theme::Tone::Neutral)
            };
            theme::pill(ui, uu_i18n::text(status_label), tone);
            muted(
                ui,
                uu_i18n::text("仅保存在本机系统凭据库中，不写入配置文件，也不会上传给远端。"),
            );
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            let hint = if self.windows_login.saved {
                uu_i18n::text("输入新密码替换（留空则仅保存下方选项）")
            } else {
                uu_i18n::text("输入 Windows 登录密码或 PIN")
            };
            let width = ui.available_width().clamp(180.0, 320.0);
            ui.add_enabled(
                has_config && !busy,
                theme::Input::new(&mut *self.windows_login.password)
                    .hint_text(hint)
                    .password(!self.windows_login.show_password)
                    .desired_width(width),
            );
            let toggle_label = if self.windows_login.show_password {
                uu_i18n::text("隐藏")
            } else {
                uu_i18n::text("显示")
            };
            if ui
                .add_enabled(!busy, theme::ghost_button(toggle_label).small())
                .clicked()
            {
                self.windows_login.show_password = !self.windows_login.show_password;
            }
        });
        ui.add_space(6.0);
        ui.add_enabled_ui(has_config && !busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::switch(
                    ui,
                    &mut self.windows_login.prefs.auto_unlock,
                    uu_i18n::text("连接锁屏时自动输入密码"),
                )
                .on_hover_text(uu_i18n::text(
                    "连接远端 Windows 时若检测到处于锁屏状态，将自动唤醒锁屏并输入已保存的密码。",
                ));
                ui.add_space(12.0);
                theme::switch(
                    ui,
                    &mut self.windows_login.prefs.press_enter,
                    uu_i18n::text("输入后自动按回车提交"),
                )
                .on_hover_text(uu_i18n::text(
                    "Windows 账户密码登录建议开启；Windows Hello PIN 通常输完自动登录，可按需关闭。",
                ));
            });
        });
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            let can_save = has_config && !busy && (!self.windows_login.password.is_empty() || self.windows_login.saved);
            let save_label = if self.windows_login.password.is_empty() && self.windows_login.saved {
                uu_i18n::text("保存选项")
            } else {
                uu_i18n::text("保存密码")
            };
            if ui
                .add_enabled(can_save, theme::primary_button(save_label).small())
                .clicked()
            {
                let password = if self.windows_login.password.is_empty() {
                    None
                } else {
                    Some(self.windows_login.password.clone())
                };
                if let Some(secret) = password.as_deref() {
                    if let Err(err) = device_login_secret::validate_password(secret) {
                        self.windows_login.notice.clear();
                        self.windows_login.error = err.to_string();
                        return;
                    }
                }
                if let Some(config) = self.service_config.clone() {
                    let device_id = profile.id.clone();
                    let device_name = profile.name.clone();
                    let prefs = self.windows_login.prefs;
                    self.windows_login.start(ui.ctx(), move || {
                        device_login_secret::save(
                            &config,
                            &device_id,
                            &device_name,
                            password.as_deref().map(String::as_str),
                            prefs,
                        )
                        .map(|()| WindowsLoginOutcome::Saved(prefs))
                        .map_err(|err| uu_i18n::format!("无法保存 Windows 登录密码：{err:#}"))
                    });
                }
            }
            if self.windows_login.saved {
                if ui
                    .add_enabled(
                        has_config && !busy,
                        theme::secondary_button(uu_i18n::text("忘记密码")).small(),
                    )
                    .clicked()
                {
                    if let Some(config) = self.service_config.clone() {
                        let device_id = profile.id.clone();
                        self.windows_login.start(ui.ctx(), move || {
                            device_login_secret::forget(&config, &device_id)
                                .map(|()| WindowsLoginOutcome::Forgotten)
                                .map_err(|err| uu_i18n::format!("无法清除 Windows 登录密码：{err:#}"))
                        });
                    }
                }
            }
            if busy {
                ui.spinner();
                ui.weak(uu_i18n::text("正在处理系统凭据库…"));
            }
        });
        if !self.windows_login.notice.is_empty() {
            ui.add_space(4.0);
            ui.colored_label(palette.success, &self.windows_login.notice);
        }
        if !self.windows_login.error.is_empty() {
            ui.add_space(4.0);
            ui.colored_label(palette.danger, &self.windows_login.error);
        }
    }
}

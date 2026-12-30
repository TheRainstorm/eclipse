//! Client actions for the host-owned workstation lock policy and remote system actions.
use eframe::egui;
use uu_core::host_lock::SystemAction;

impl crate::App {
    pub(super) fn current_stream_exit(&mut self) {
        self.stream_menu.open = false;
        if let Some(tabs) = &self.workspace_tabs {
            tabs.actions
                .borrow_mut()
                .push(crate::stream_workspace::Action::CloseGroup(tabs.active));
        } else {
            self.disconnect();
        }
    }
    pub(super) fn set_stream_exit_lock(&mut self, choice: Option<bool>) {
        self.preferences.exit_lock = choice;
        if let Some(handle) = self.controller.as_ref() {
            handle.stats.desktop_lock.prefer_exit_lock(choice);
        }
        if let Some(tabs) = &self.workspace_tabs {
            tabs.actions.borrow_mut().push(crate::stream_workspace::Action::SetExitLock(tabs.active, choice));
        }
    }
    fn submit_system_action(&mut self, ctx: &egui::Context, action: SystemAction) {
        let Some(stats) = self.controller.as_ref().map(|h| h.stats.clone()) else {
            return;
        };
        self.release_all_keys();
        self.release_pointer_capture(ctx);
        match stats.desktop_lock.request_system_action(action) {
            Ok(()) => {
                let action = action.label();
                self.native_ui.feedback.report(
                    crate::ui_feedback::Scope::Stream,
                    crate::ui_feedback::Kind::Progress,
                    uu_i18n::format!("正在请求远端执行：{action}"),
                );
            }
            Err(error) => self
                .native_ui
                .feedback
                .error(crate::ui_feedback::Scope::Stream, error.to_string()),
        }
    }
    pub(super) fn remote_lock_menu(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.controller.as_ref() else {
            return;
        };
        let stats = handle.stats.clone();
        let status = stats.desktop_lock.status();
        let actions = stats.desktop_lock.system_actions();
        let device_id = self.active_device_id().map(str::to_owned);
        let has_saved_login = self
            .config
            .as_ref()
            .zip(device_id.as_deref())
            .and_then(|(config, id)| crate::device_login_secret::prefs(config, id))
            .is_some();
        let c = crate::stream_menu::cc_colors_from_ui(ui);
        if status.is_none() && actions.is_none() && !has_saved_login {
            ui.label(
                egui::RichText::new(uu_i18n::text("当前连接未提供锁屏与电源控制"))
                    .size(11.5)
                    .color(c.muted),
            );
            return;
        }
        let mut need_divider = false;
        if has_saved_login {
            let can_input = handle.native_input.is_some()
                && stats.capabilities.allows(uu_core::capabilities::Capability::Input)
                && stats
                    .native_text_supported
                    .load(std::sync::atomic::Ordering::Acquire);
            let enabled = can_input && !self.remote_unlock.busy();
            let hint = if !stats
                .native_text_supported
                .load(std::sync::atomic::Ordering::Acquire)
            {
                "当前被控端不支持文本密码输入（需 Windows 被控端）。"
            } else if !stats.capabilities.allows(uu_core::capabilities::Capability::Input) {
                "当前会话没有远端键盘控制权限。"
            } else {
                "唤醒远端锁屏并自动输入保存在本机系统凭据库中的 Windows 登录密码。"
            };
            let btn = ui
                .add_enabled(
                    enabled,
                    egui::Button::new(
                        egui::RichText::new(uu_i18n::text("输入 Windows 登录密码"))
                            .size(12.0)
                            .color(if enabled { c.accent } else { c.muted }),
                    )
                    .fill(if enabled { c.accent_soft } else { c.well_bg })
                    .stroke(if enabled {
                        egui::Stroke::new(1.0, c.accent_border)
                    } else {
                        egui::Stroke::NONE
                    })
                    .rounding(8.0)
                    .min_size(egui::vec2(ui.available_width(), 30.0)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(uu_i18n::text(hint));
            if btn.clicked() {
                self.release_all_keys();
                self.release_pointer_capture(ui.ctx());
                if let Some(handle) = self.controller.as_ref() {
                    match self.remote_unlock.trigger_manual(
                        ui.ctx(),
                        self.config.as_ref(),
                        device_id.as_deref(),
                        handle,
                    ) {
                        Ok(message) => self.native_ui.feedback.report(
                            crate::ui_feedback::Scope::Stream,
                            crate::ui_feedback::Kind::Progress,
                            message,
                        ),
                        Err(error) => self
                            .native_ui
                            .feedback
                            .error(crate::ui_feedback::Scope::Stream, error),
                    }
                }
                self.stream_menu.open = false;
                ui.close_menu();
            }
            need_divider = true;
        }
        if let Some(status) = status {
            if need_divider {
                crate::stream_menu::cc_hairline(ui, &c);
            }
            let supported = stats.desktop_lock.exit_lock_supported();
            let can_change = supported && status.can_lock && status.originally_locked.is_some();
            let exit_lock = stats
                .desktop_lock
                .exit_lock_override()
                .filter(|_| can_change)
                .unwrap_or(status.originally_locked.is_some() && status.locks_on_exit());
            let hint = if !supported {
                "请更新远端 Eclipse 后台以修改本次串流的退出锁屏设置。"
            } else if !status.can_lock {
                "当前会话没有锁定远端的权限"
            } else if status.originally_locked.is_none() {
                "初始锁屏状态未知，本次不会自动锁屏"
            } else {
                "本次串流退出时生效。主机有其它会话时，继续保留远端桌面。"
            };
            if crate::stream_menu::cc_toggle_row(
                ui,
                &c,
                "cc-exit-lock",
                uu_i18n::text("退出当前串流后锁屏"),
                "",
                exit_lock,
                can_change,
            )
            .on_disabled_hover_text(uu_i18n::text(hint))
            .on_hover_text(uu_i18n::text(hint))
            .clicked()
            {
                self.set_stream_exit_lock(Some(!exit_lock));
            }
            if let Some(error) = &status.error {
                ui.colored_label(crate::theme::palette(ui.visuals()).warning, error);
            }
            ui.add_space(6.0);
            let can_lock = status.can_lock && !stats.desktop_lock.busy();
            let lock_tip = uu_i18n::text(
                "锁定远端的整个 Windows 桌面，会影响其他正在观看的客户端；断开只退出当前设备的串流。",
            );
            let mut lock_choice = None;
            ui.columns(2, |cols| {
                for (idx, (disconnect, label)) in [(false, "锁定远端"), (true, "锁定并断开")]
                    .into_iter()
                    .enumerate()
                {
                    let col = &mut cols[idx];
                    let btn = col
                        .add_enabled(
                            can_lock,
                            egui::Button::new(
                                egui::RichText::new(uu_i18n::text(label))
                                    .size(11.5)
                                    .color(if can_lock { c.text } else { c.muted }),
                            )
                            .fill(c.well_bg)
                            .stroke(egui::Stroke::NONE)
                            .rounding(8.0)
                            .min_size(egui::vec2(col.available_width(), 28.0)),
                        )
                        .on_hover_text(lock_tip);
                    if can_lock {
                        if btn.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            lock_choice = Some(disconnect);
                        }
                    }
                }
            });
            if let Some(disconnect) = lock_choice {
                self.release_all_keys();
                self.release_pointer_capture(ui.ctx());
                match stats.desktop_lock.lock(disconnect) {
                    Ok(()) => self.native_ui.feedback.report(
                        crate::ui_feedback::Scope::Stream,
                        crate::ui_feedback::Kind::Progress,
                        uu_i18n::text("正在等待远端确认锁屏"),
                    ),
                    Err(error) => self
                        .native_ui
                        .feedback
                        .error(crate::ui_feedback::Scope::Stream, error.to_string()),
                }
                self.stream_menu.open = false;
                ui.close_menu();
            }
            need_divider = true;
        }
        if let Some(caps) = actions {
            if caps.sas || caps.power {
                if need_divider {
                    crate::stream_menu::cc_hairline(ui, &c);
                }
                let busy = stats.desktop_lock.action_busy();
                if caps.sas {
                    let sas_enabled = caps.sas && !busy;
                    let sas_btn = ui
                        .add_enabled(
                            sas_enabled,
                            egui::Button::new(
                                egui::RichText::new(SystemAction::SendSas.label())
                                    .size(11.5)
                                    .color(if sas_enabled { c.text } else { c.muted }),
                            )
                            .fill(c.well_bg)
                            .stroke(egui::Stroke::NONE)
                            .rounding(8.0)
                            .min_size(egui::vec2(ui.available_width(), 28.0)),
                        )
                        .on_hover_text(uu_i18n::text("向被控端发送安全注意序列 (Ctrl+Alt+Del)，需要远端以后台服务运行且当前会话有键盘控制权。"));
                    if sas_enabled && sas_btn.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        self.submit_system_action(ui.ctx(), SystemAction::SendSas);
                        self.stream_menu.open = false;
                        ui.close_menu();
                    }
                    if caps.power {
                        ui.add_space(6.0);
                    }
                }
                if caps.power {
                    let power_enabled = caps.power && !busy;
                    let mut chosen_power = None;
                    let tip = uu_i18n::text("需要被控端授出「管理服务」权限；点击后会弹出二次确认窗口。");
                    ui.columns(3, |cols| {
                        for (idx, action) in [SystemAction::Reboot, SystemAction::Sleep, SystemAction::Shutdown]
                            .into_iter()
                            .enumerate()
                        {
                            let danger = action == SystemAction::Shutdown;
                            let col = &mut cols[idx];
                            let (fill, fg, stroke) = if !power_enabled {
                                (c.well_bg, c.muted, egui::Stroke::NONE)
                            } else if danger {
                                (c.danger_soft, c.danger, egui::Stroke::new(1.0, c.danger_border))
                            } else {
                                (c.well_bg, c.text, egui::Stroke::NONE)
                            };
                            let btn = col
                                .add_enabled(
                                    power_enabled,
                                    egui::Button::new(egui::RichText::new(action.label()).size(11.5).color(fg))
                                        .fill(fill)
                                        .stroke(stroke)
                                        .rounding(8.0)
                                        .min_size(egui::vec2(col.available_width(), 28.0)),
                                )
                                .on_hover_text(tip);
                            if power_enabled && btn.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                chosen_power = Some(action);
                            }
                        }
                    });
                    if let Some(action) = chosen_power {
                        self.pending_power_confirm = Some(action);
                        self.suspend_stream_input_for_dialog();
                        ui.close_menu();
                    }
                }
            }
        }
    }
    pub(super) fn poll_remote_lock(&mut self, ctx: &egui::Context) {
        self.poll_screenshot_feedback(ctx);
        let device_id = self.active_device_id().map(str::to_owned);
        let is_primary = self.is_primary_stream_view();
        let Some(handle) = self.controller.as_ref() else {
            self.pending_power_confirm = None;
            self.remote_unlock.reset();
            return;
        };
        let stats = handle.stats.clone();
        let frames_received = stats.decoded_total.load(std::sync::atomic::Ordering::Acquire);
        if let Some(feedback) = self.remote_unlock.poll(
            ctx,
            self.config.as_ref(),
            device_id.as_deref(),
            is_primary,
            handle,
            frames_received,
        ) {
            match feedback {
                crate::remote_unlock::Feedback::Progress(message) => self.native_ui.feedback.report(
                    crate::ui_feedback::Scope::Stream,
                    crate::ui_feedback::Kind::Progress,
                    message,
                ),
                crate::remote_unlock::Feedback::Success(message) => self
                    .native_ui
                    .feedback
                    .success(crate::ui_feedback::Scope::Stream, message),
                crate::remote_unlock::Feedback::Error(error) => self
                    .native_ui
                    .feedback
                    .error(crate::ui_feedback::Scope::Stream, error),
            }
        }
        if let Some(result) = stats.desktop_lock.take_result() {
            if let Some(error) = result.error {
                self.native_ui
                    .feedback
                    .error(crate::ui_feedback::Scope::Stream, error);
            } else if result.disconnect {
                self.current_stream_exit();
            } else {
                self.native_ui.feedback.success(
                    crate::ui_feedback::Scope::Stream,
                    uu_i18n::text("已确认远端锁屏"),
                );
            }
        }
        if let Some(result) = stats.desktop_lock.take_action_result() {
            if let Some(error) = result.error {
                self.native_ui
                    .feedback
                    .error(crate::ui_feedback::Scope::Stream, error);
            } else {
                let action = result.action.label();
                self.native_ui.feedback.success(
                    crate::ui_feedback::Scope::Stream,
                    uu_i18n::format!("已提交远端操作：{action}"),
                );
            }
        }
        if stats.desktop_lock.busy() || stats.desktop_lock.action_busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        self.power_confirm_dialog_ui(ctx);
    }
    fn power_confirm_dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(action) = self.pending_power_confirm else {
            return;
        };
        let mut open = true;
        let mut confirmed = false;
        let mut cancelled = false;
        let palette = crate::theme::palette(&ctx.style().visuals);
        let warning = match action {
            SystemAction::Reboot => uu_i18n::text("确定要立即重启被控端吗？未保存的工作可能会丢失，当前串流将断开。"),
            SystemAction::Shutdown => uu_i18n::text("确定要立即关闭被控端电源吗？未保存的工作可能会丢失，关机后需现场或通过远程唤醒开机。"),
            SystemAction::Sleep => uu_i18n::text("确定要让被控端进入休眠/睡眠状态吗？当前串流将断开。"),
            SystemAction::SendSas => "",
        };
        egui::Window::new(uu_i18n::text("确认系统操作"))
            .id(egui::Id::new("remote-power-confirm-dialog"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(palette.overlay)
                    .rounding(crate::theme::RADIUS)
                    .inner_margin(16.0),
            )
            .show(ctx, |ui| {
                ui.strong(action.label());
                ui.add_space(6.0);
                ui.add(egui::Label::new(warning).wrap());
                ui.add_space(14.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(crate::theme::danger_button(uu_i18n::text("确认执行")))
                        .clicked()
                    {
                        confirmed = true;
                    }
                    if ui
                        .add(crate::theme::secondary_button(uu_i18n::text("取消")))
                        .clicked()
                    {
                        cancelled = true;
                    }
                });
            });
        if confirmed {
            self.pending_power_confirm = None;
            self.submit_system_action(ctx, action);
        } else if !open || cancelled {
            self.pending_power_confirm = None;
        }
    }
}

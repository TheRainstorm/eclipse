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
        if status.is_none() && actions.is_none() && !has_saved_login {
            return;
        }
        if has_saved_login {
            ui.separator();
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
            if crate::theme::menu_action(ui, enabled, uu_i18n::text("输入 Windows 登录密码"))
                .on_hover_text(uu_i18n::text(hint))
                .clicked()
            {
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
        }
        if let Some(status) = status {
            ui.separator();
            let supported = stats.desktop_lock.exit_lock_supported();
            let can_change = supported && status.can_lock && status.originally_locked.is_some();
            let mut exit_lock = stats.desktop_lock.exit_lock_override()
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
            if ui.add_enabled_ui(can_change, |ui| {
                crate::theme::switch(ui, &mut exit_lock, uu_i18n::text("退出当前串流后锁屏"))
            }).inner.on_hover_text(uu_i18n::text(hint)).changed() {
                self.set_stream_exit_lock(Some(exit_lock));
            }
            if let Some(error) = &status.error {
                ui.colored_label(crate::theme::palette(ui.visuals()).warning, error);
            }
            for (disconnect, label) in [(false, "锁定远端"), (true, "锁定远端并断开")] {
                if crate::theme::menu_action(ui, status.can_lock && !stats.desktop_lock.busy(), uu_i18n::text(label))
                    .on_hover_text(uu_i18n::text("锁定远端的整个 Windows 桌面，会影响其他正在观看的客户端；断开只退出当前设备的串流。"))
                    .clicked() {
                    self.release_all_keys(); self.release_pointer_capture(ui.ctx());
                    match stats.desktop_lock.lock(disconnect) {
                        Ok(()) => self.native_ui.feedback.report(crate::ui_feedback::Scope::Stream, crate::ui_feedback::Kind::Progress,
                            uu_i18n::text("正在等待远端确认锁屏")),
                        Err(error) => self.native_ui.feedback.error(crate::ui_feedback::Scope::Stream, error.to_string()),
                    }
                    self.stream_menu.open = false; ui.close_menu();
                }
            }
        }
        if let Some(caps) = actions {
            if caps.sas || caps.power {
                ui.separator();
                let busy = stats.desktop_lock.action_busy();
                if crate::theme::menu_action(ui, caps.sas && !busy, SystemAction::SendSas.label())
                    .on_hover_text(uu_i18n::text("向被控端发送安全注意序列 (Ctrl+Alt+Del)，需要远端以后台服务运行且当前会话有键盘控制权。"))
                    .clicked()
                {
                    self.submit_system_action(ui.ctx(), SystemAction::SendSas);
                    self.stream_menu.open = false;
                    ui.close_menu();
                }
                for action in [SystemAction::Reboot, SystemAction::Sleep, SystemAction::Shutdown] {
                    if crate::theme::menu_action(ui, caps.power && !busy, action.label())
                        .on_hover_text(uu_i18n::text("需要被控端授出「管理服务」权限；点击后会弹出二次确认窗口。"))
                        .clicked()
                    {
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

//! Stream-window file transfer, progress HUD, and port-forwarding dialog.
pub(super) mod hud;
use super::{theme, App};
use eframe::egui::{self, Align2, Color32, Vec2};
use uu_core::file_transfer::{
    TransferDirection, TransferSnapshot, TransferStatus, TransportMode,
};
use uu_core::port_forward::ForwardRule;
use uu_plugin_sdk::ui::Icon;

#[derive(Clone, Default)]
pub(super) struct ForwardDraft {
    pub name: String,
    pub local_port: String,
    pub remote_port: String,
    pub auto_start: bool,
    pub error: String,
}

impl ForwardDraft {
    pub fn clear(&mut self) {
        self.name.clear();
        self.local_port.clear();
        self.remote_port.clear();
        self.auto_start = false;
        self.error.clear();
    }

    pub fn build_rule(&self) -> Result<ForwardRule, String> {
        let local_port: u16 = self
            .local_port
            .trim()
            .parse()
            .map_err(|_| uu_i18n::text("请输入有效的本地端口 (1-65535)").to_owned())?;
        let remote_port: u16 = self
            .remote_port
            .trim()
            .parse()
            .map_err(|_| uu_i18n::text("请输入有效的远端端口 (1-65535)").to_owned())?;
        ForwardRule::new(&self.name, local_port, remote_port, self.auto_start)
            .map_err(|e| e.to_string())
    }
}

pub(super) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn format_speed(bytes_per_sec: f64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes_per_sec >= MB {
        format!("{:.1} MB/s", bytes_per_sec / MB)
    } else if bytes_per_sec >= KB {
        format!("{:.1} KB/s", bytes_per_sec / KB)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

pub(super) fn format_eta(secs: f64) -> String {
    let s = secs.ceil().max(1.0) as u64;
    if s >= 3600 {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalAction {
    CopyPath,
    CopyFileName,
    Reveal,
    RevealRemote,
    CopyError,
    CopyReason,
}

impl TerminalAction {
    fn label(self) -> &'static str {
        match self {
            Self::CopyPath => uu_i18n::text("复制路径"),
            Self::CopyFileName => uu_i18n::text("复制文件名"),
            Self::Reveal => uu_i18n::text("打开位置"),
            Self::RevealRemote => uu_i18n::text("打开远端位置"),
            Self::CopyError => uu_i18n::text("复制错误"),
            Self::CopyReason => uu_i18n::text("复制原因"),
        }
    }

    fn clipboard_text<'a>(self, snapshot: &'a TransferSnapshot) -> Option<&'a str> {
        match (self, &snapshot.status) {
            (Self::CopyPath, TransferStatus::Completed { saved_path }) => Some(saved_path),
            (Self::CopyFileName, TransferStatus::Completed { saved_path }) => saved_path
                .rsplit(['/', '\\']).next().filter(|name| !name.is_empty()),
            (Self::CopyError, TransferStatus::Failed { reason })
            | (Self::CopyReason, TransferStatus::Cancelled { reason }) => Some(reason),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct HudInput {
    bounds: Option<egui::Rect>,
    selected: bool,
}

impl HudInput {
    fn set_bounds(&mut self, bounds: Option<egui::Rect>) {
        self.bounds = bounds;
        if bounds.is_none() {
            self.selected = false;
        }
    }

    pub(super) fn update(&mut self, focused: bool, events: &[egui::Event]) {
        self.selected = super::input_capture::local_selection(self.selected, self.bounds, focused, events);
    }

    pub(super) fn keyboard_owned(&self) -> bool {
        self.selected
    }
}

fn terminal_actions(
    direction: TransferDirection,
    status: &TransferStatus,
) -> Vec<TerminalAction> {
    match status {
        TransferStatus::Completed { .. } => {
            let reveal = match direction {
                TransferDirection::Upload => TerminalAction::RevealRemote,
                TransferDirection::Download => TerminalAction::Reveal,
            };
            vec![TerminalAction::CopyPath, TerminalAction::CopyFileName, reveal]
        }
        TransferStatus::Failed { .. } => vec![TerminalAction::CopyError],
        TransferStatus::Cancelled { .. } => vec![TerminalAction::CopyReason],
        TransferStatus::Queued | TransferStatus::Transferring | TransferStatus::Verifying => {
            Vec::new()
        }
    }
}

fn terminal_actions_ui(ui: &mut egui::Ui, client: &uu_core::file_transfer::Client, snapshot: &TransferSnapshot) {
    let actions = terminal_actions(snapshot.direction, &snapshot.status);
    if actions.is_empty() {
        return;
    }
    let (opening, error) = client.location_status(snapshot.transfer_id);
    ui.horizontal_wrapped(|ui| {
        for action in actions {
            let reveal = matches!(action, TerminalAction::Reveal | TerminalAction::RevealRemote);
            if ui.add_enabled(!opening || !reveal, theme::ghost_button(action.label()).small()).clicked() {
                if reveal {
                    client.open_location(snapshot.transfer_id);
                    ui.ctx().request_repaint();
                } else if let Some(text) = action.clipboard_text(snapshot) {
                    ui.ctx().copy_text(text.to_owned());
                }
            }
        }
        if opening {
            ui.spinner();
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
        }
    });
    if let Some(error) = error {
        ui.colored_label(theme::palette(ui.visuals()).warning, error);
    }
}

impl App {
    pub(super) fn open_port_forward_dialog(&mut self) {
        self.port_forward_open = true;
        self.suspend_stream_input_for_dialog();
    }

    /// A local modal must take ownership before the next egui frame. Merely
    /// setting the dialog flag leaves the Windows low-level hook swallowing keys
    /// for one frame, which can make IME and text input appear frozen.
    pub(super) fn suspend_stream_input_for_dialog(&mut self) {
        self.stream_menu.open=false;self.displays.menu_open=false;
        self.context.memory_mut(|m|m.close_popup());
        self.release_all_keys();
        self.release_pointer_capture(&self.context.clone());
        self.platform.window_keyboard(false,false,false,&self.preferences.hotkeys);
        self.platform.capture_keyboard(false);
        self.native_keyboard_capture=false;self.native_window_keyboard=false;
        self.context.request_repaint();
    }

    /// Listen to OS file drag-and-drop on the streaming window.
    pub(super) fn handle_stream_file_drop(&mut self, ctx: &egui::Context) {
        let Some(handle) = self.controller.as_ref() else {
            return;
        };
        let (hovered, dropped) = ctx.input(|i| {
            let hovered = !i.raw.hovered_files.is_empty();
            let dropped: Vec<std::path::PathBuf> = i
                .raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect();
            (hovered, dropped)
        });

        if hovered {
            let screen = ctx.screen_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("stream-file-drop-overlay"),
            ));
            let palette = theme::palette(&ctx.style().visuals);
            painter.rect_filled(screen, 0.0, Color32::from_black_alpha(98));
            let box_rect = egui::Rect::from_center_size(screen.center(), Vec2::new(360.0, 96.0));
            painter.rect_filled(box_rect, 12.0, palette.card);
            painter.rect_stroke(
                box_rect,
                12.0,
                egui::Stroke::new(2.0, palette.accent),
            );
            painter.text(
                box_rect.center(),
                Align2::CENTER_CENTER,
                uu_i18n::text("松开鼠标发送文件到远端"),
                egui::FontId::proportional(18.0),
                palette.text,
            );
        }

        if !dropped.is_empty() {
            if !handle.stats.file_transfer.available() {
                self.native_ui.feedback.report(
                    super::ui_feedback::Scope::Stream,
                    super::ui_feedback::Kind::Error,
                    uu_i18n::text("文件传输尚未就绪，请检查远端服务版本和文件传输权限").to_owned(),
                );
                ctx.request_repaint();
                return;
            }
            let mut failed = Vec::new();
            for path in dropped {
                if let Err(err) = handle.stats.file_transfer.send_file(path) {
                    failed.push(err.to_string());
                }
            }
            if !failed.is_empty() {
                self.native_ui.feedback.report(
                    super::ui_feedback::Scope::Stream,
                    super::ui_feedback::Kind::Error,
                    failed.join("；"),
                );
            }
            ctx.request_repaint();
        }
    }

    /// Paint compact floating file-transfer progress cards in the bottom-right corner of the stream window.
    pub(super) fn paint_transfer_hud(&mut self, ctx: &egui::Context) -> Option<egui::Rect> {
        let Some(handle) = self.controller.as_ref() else {
            self.transfer_hud.set_bounds(None);
            return None;
        };
        let snapshots = handle.stats.file_transfer.snapshot();
        if snapshots.is_empty() {
            self.transfer_hud.set_bounds(None);
            return None;
        }
        let has_active = snapshots.iter().any(|s| !s.status.is_terminal());
        if has_active {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }

        let bounds = hud::transfer_panel(ctx, &handle.stats.file_transfer, &snapshots);
        self.transfer_hud.set_bounds(Some(bounds));
        Some(bounds)
    }

    /// Lightweight "工具" (wrench) submenu body: only pure menu rows (never embeds TextEdit inside popup).
    pub(super) fn tools_menu(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.controller.as_ref() else {
            ui.add_enabled(false, egui::Label::new(uu_i18n::text("尚未连接到远端设备")));
            return;
        };
        let ft = handle.stats.file_transfer.clone();
        let pf = handle.stats.port_forward.clone();
        let ft_ready = ft.available();
        let pf_ready = pf.available();

        if super::stream_menu::menu_row(
            ui, uu_i18n::text("远端会话中心"), Some(Icon::Grid), false, false,
            &self.preferences.hotkeys.label(uu_core::hotkeys::Action::SessionCenter), false,
        ).clicked() {
            self.show_stream_center(ui.ctx(), false);
        }
        ui.separator();
        let mode_hint = if !ft_ready {
            "未就绪"
        } else if ft.direct_active() {
            "P2P直连"
        } else {
            "回退通道"
        };

        if ui
            .add_enabled_ui(ft_ready, |ui| {
                super::stream_menu::menu_row(
                    ui,
                    uu_i18n::text("发送文件到远端…"),
                    Some(Icon::Folder),
                    false,
                    false,
                    mode_hint,
                    false,
                )
            })
            .inner
            .on_hover_text(uu_i18n::text(
                "选择本地文件发送到远端系统的下载目录；也可直接将文件拖入串流窗口。",
            ))
            .clicked()
        {
            let transfer_client = ft.clone();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let dialog=rfd::FileDialog::new().set_title(uu_i18n::text("选择要发送到远端的文件"));
                if let Some(files) = dialog.pick_files() {
                    for path in files {
                        let _ = transfer_client.send_file(path);
                    }
                    ctx.request_repaint();
                }
            });
            self.stream_menu.open = false;
            ui.ctx().memory_mut(|m| m.close_popup());
        }

        ui.separator();

        let active_count = pf.snapshots().iter().filter(|s| s.active).count();
        let pf_hint = if !pf_ready {
            "未就绪".to_owned()
        } else if active_count > 0 {
            format!("{active_count} 运行中")
        } else {
            String::new()
        };

        if ui
            .add_enabled_ui(pf_ready, |ui| {
                super::stream_menu::menu_row(
                    ui,
                    uu_i18n::text("端口转发…"),
                    Some(Icon::Link),
                    false,
                    false,
                    &pf_hint,
                    false,
                )
            })
            .inner
            .on_hover_text(uu_i18n::text(
                "管理当前会话的 TCP 端口转发隧道，或快速开启临时端口转发。",
            ))
            .clicked()
        {
            self.open_port_forward_dialog();
        }

        ui.separator();

        let has_frame = self
            .textures
            .get(&self.selected_track)
            .is_some_and(|t| !t.size().contains(&0));
        if ui
            .add_enabled_ui(has_frame, |ui| {
                super::stream_menu::menu_row(
                    ui,
                    uu_i18n::text("截图复制到剪贴板"),
                    Some(Icon::Copy),
                    false,
                    false,
                    "",
                    false,
                )
            })
            .inner
            .on_hover_text(uu_i18n::text("将当前远端画面原分辨率复制到本地剪贴板。"))
            .clicked()
        {
            self.capture_screenshot(ui.ctx(), false);
            self.stream_menu.open = false;
            ui.ctx().memory_mut(|m| m.close_popup());
        }
        if ui
            .add_enabled_ui(has_frame, |ui| {
                super::stream_menu::menu_row(
                    ui,
                    uu_i18n::text("截图保存到本地…"),
                    Some(Icon::Picture),
                    false,
                    false,
                    "",
                    false,
                )
            })
            .inner
            .on_hover_text(uu_i18n::text("将当前远端画面原分辨率保存为 PNG 图片。"))
            .clicked()
        {
            self.capture_screenshot(ui.ctx(), true);
            self.stream_menu.open = false;
            ui.ctx().memory_mut(|m| m.close_popup());
        }
    }

    pub(super) fn capture_screenshot(&mut self, ctx: &egui::Context, save_file: bool) {
        let Some(texture) = self.textures.get(&self.selected_track) else {
            self.native_ui.feedback.error(
                super::ui_feedback::Scope::Stream,
                uu_i18n::text("尚无串流画面").to_owned(),
            );
            return;
        };
        let image = match texture.screenshot() {
            Ok(image) => image,
            Err(error) => {
                self.native_ui
                    .feedback
                    .error(super::ui_feedback::Scope::Stream, error);
                return;
            }
        };
        let width = image.size[0] as u32;
        let height = image.size[1] as u32;
        let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        self.screenshot_feedback = Some(rx);
        self.native_ui.feedback.report(
            super::ui_feedback::Scope::Stream,
            super::ui_feedback::Kind::Progress,
            uu_i18n::text("正在处理截图…"),
        );
        let ctx = ctx.clone();
        let window_id = self
            .clipboard_window
            .load(std::sync::atomic::Ordering::Acquire);
        std::thread::Builder::new()
            .name("eclipse-screenshot".into())
            .spawn(move || {
                let result = if save_file {
                    let now = time::OffsetDateTime::now_local()
                        .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
                    let default_name = format!(
                        "eclipse-{:04}{:02}{:02}-{:02}{:02}{:02}.png",
                        now.year(),
                        now.month() as u8,
                        now.day(),
                        now.hour(),
                        now.minute(),
                        now.second(),
                    );
                    let dialog = rfd::FileDialog::new()
                        .set_title(uu_i18n::text("保存远端截图"))
                        .set_file_name(&default_name)
                        .add_filter("PNG", &["png"]);
                    match dialog.save_file() {
                        Some(path) => match image::RgbaImage::from_raw(width, height, rgba) {
                            Some(buf) => buf
                                .save(&path)
                                .map(|()| {
                                    let display = path.display().to_string();
                                    uu_i18n::format!("截图已保存：{display}")
                                })
                                .map_err(|e| format!("{e}")),
                            None => Err("截图像素数据不完整".into()),
                        },
                        None => Ok(String::new()),
                    }
                } else {
                    uu_clipboard::write_rgba_image(window_id, width, height, rgba)
                        .map(|()| uu_i18n::text("截图已复制到剪贴板").to_owned())
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            })
            .ok();
    }

    pub(super) fn poll_screenshot_feedback(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.screenshot_feedback else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(message)) => {
                self.screenshot_feedback = None;
                if message.is_empty() {
                    self.native_ui.feedback.clear();
                } else {
                    self.native_ui
                        .feedback
                        .success(super::ui_feedback::Scope::Stream, message);
                }
            }
            Ok(Err(error)) => {
                self.screenshot_feedback = None;
                self.native_ui
                    .feedback
                    .error(super::ui_feedback::Scope::Stream, error);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.screenshot_feedback = None;
                self.native_ui.feedback.clear();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        }
    }

    /// Render the dedicated Remote File Browser and Port Forwarding dialogs when open.
    pub(super) fn transfer_dialogs_ui(&mut self, ctx: &egui::Context) {
        if self.stream_target.is_none() || self.controller.is_none() {self.port_forward_open=false;return;}
        if self.port_forward_open {self.port_forward_dialog_ui(ctx);}
    }

    fn port_forward_dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(handle) = self.controller.as_ref() else {
            self.port_forward_open = false;
            return;
        };
        let pf = handle.stats.port_forward.clone();
        let running = pf.snapshots();
        if !running.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }

        let mut open = self.port_forward_open;
        let palette = theme::palette(&ctx.style().visuals);

        egui::Window::new(uu_i18n::text("端口转发"))
            .id(egui::Id::new("port-forward-dialog"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(palette.overlay)
                    .rounding(theme::RADIUS)
                    .inner_margin(14.0),
            )
            .show(ctx, |ui| {
                ui.set_width(452.0);
                if !pf.available() {
                    ui.colored_label(
                        palette.danger,
                        uu_i18n::text("端口转发通道未就绪或远端主机未授权"),
                    );
                    return;
                }

                ui.strong(uu_i18n::text("当前活动隧道"));
                ui.add_space(6.0);
                if running.is_empty() {
                    ui.weak(uu_i18n::text("当前没有运行中的端口转发隧道。"));
                } else {
                    egui::ScrollArea::vertical()
                        .max_height(200.0)
                        .show(ui, |ui| {
                            egui::Grid::new("active-port-forwards-grid")
                                .num_columns(3)
                                .striped(true)
                                .spacing([12.0, 8.0])
                                .show(ui, |ui| {
                                    for st in &running {
                                        ui.horizontal(|ui| {
                                            let (dot, color) = if st.active {
                                                ("●", palette.success)
                                            } else {
                                                ("○", palette.danger)
                                            };
                                            ui.colored_label(color, dot);
                                            ui.label(format!(
                                                "{}  127.0.0.1:{} → :{}",
                                                st.rule.display_name(),
                                                st.rule.local_port,
                                                st.rule.remote_port
                                            ));
                                        });
                                        if let Some(err) = &st.error {
                                            ui.colored_label(palette.danger, err);
                                        } else {
                                            ui.weak(format!(
                                                "{} 连接 · ↑{} ↓{}",
                                                st.active_connections,
                                                format_bytes(st.bytes_tx),
                                                format_bytes(st.bytes_rx)
                                            ));
                                        }
                                        if ui
                                            .add(
                                                theme::secondary_button(uu_i18n::text("停止"))
                                                    .small(),
                                            )
                                            .clicked()
                                        {
                                            pf.stop_rule(&st.rule.id);
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);
                ui.strong(uu_i18n::text("快速开启临时转发"));
                ui.add_space(6.0);

                let mut submit = false;
                ui.horizontal(|ui| {
                    ui.add(
                        theme::Input::new(&mut self.forward_draft.name)
                            .hint_text(uu_i18n::text("名称(可选)"))
                            .desired_width(110.0)
                            .compact(true),
                    );
                    ui.label("127.0.0.1:");
                    let local_r = ui.add(
                        theme::Input::new(&mut self.forward_draft.local_port)
                            .hint_text("8080")
                            .desired_width(68.0)
                            .compact(true),
                    );
                    ui.label("→ :");
                    let remote_r = ui.add(
                        theme::Input::new(&mut self.forward_draft.remote_port)
                            .hint_text("8080")
                            .desired_width(68.0)
                            .compact(true),
                    );
                    if (local_r.lost_focus() || remote_r.lost_focus())
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        submit = true;
                    }
                    if ui
                        .add(theme::primary_button(uu_i18n::text("开启")).small())
                        .clicked()
                    {
                        submit = true;
                    }
                });

                if submit {
                    match self.forward_draft.build_rule() {
                        Ok(rule) => {
                            if let Err(err) = pf.start_rule(rule) {
                                self.forward_draft.error = err.to_string();
                            } else {
                                self.forward_draft.clear();
                            }
                        }
                        Err(msg) => self.forward_draft.error = msg,
                    }
                }

                if !self.forward_draft.error.is_empty() {
                    ui.add_space(4.0);
                    ui.colored_label(palette.danger, &self.forward_draft.error);
                }
            });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            open = false;
        }
        self.port_forward_open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(direction: TransferDirection, status: TransferStatus) -> TransferSnapshot {
        TransferSnapshot {
            transfer_id: 7,
            direction,
            file_name: "sample.bin".into(),
            local_path: std::path::PathBuf::from("/tmp/sample.bin"),
            total_bytes: 1536,
            transferred_bytes: 1536,
            speed_bytes_per_sec: 1024.0,
            eta_secs: None,
            mode: TransportMode::DirectP2p,
            status,
        }
    }

    #[test]
    fn transfer_hud_keeps_controls_and_selectable_detail_inside_a_small_viewport() {
        let ctx = egui::Context::default();
        theme::apply_color_theme(&ctx, theme::ColorTheme::SkyBlue);
        let client = uu_core::file_transfer::Client::new();
        let mut active = snapshot(TransferDirection::Upload, TransferStatus::Transferring);
        active.file_name = "long file name ".repeat(12);
        active.transfer_id = 8;
        let saved = snapshot(TransferDirection::Download, TransferStatus::Completed {
            saved_path: "Downloads/sample.bin".into(),
        });
        let rows = [saved, active];
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(360., 460.));
        let mut bounds = egui::Rect::NOTHING;
        let mut cancel = None;
        let mut copy = None;
        for _ in 0..3 {
            let output = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                bounds = hud::transfer_panel(ctx, &client, &rows);
            });
            copy = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == uu_i18n::text("复制路径") =>
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center()),
                _ => None,
            });
            cancel = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == uu_i18n::text("取消") =>
                    Some(t.galley.rect.translate(t.pos.to_vec2())),
                _ => None,
            });
        }
        assert!(screen.contains_rect(bounds), "{screen:?} {bounds:?}");
        assert!(bounds.contains_rect(cancel.expect("long filenames must leave Cancel visible")));
        let pos = copy.expect("completed transfers must keep the copy action");
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events: [true, false].into_iter().map(|pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
            }).collect(),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| { hud::transfer_panel(ctx, &client, &rows); });
        assert_eq!(output.platform_output.copied_text, "Downloads/sample.bin");
    }

    #[test]
    fn completed_transfers_reveal_on_the_receiving_side_only() {
        let download = snapshot(
            TransferDirection::Download,
            TransferStatus::Completed {
                saved_path: "/tmp/received/sample.bin".into(),
            },
        );
        assert_eq!(
            terminal_actions(download.direction, &download.status),
            [
                TerminalAction::CopyPath,
                TerminalAction::CopyFileName,
                TerminalAction::Reveal,
            ]
        );
        assert_eq!(
            TerminalAction::CopyPath.clipboard_text(&download),
            Some("/tmp/received/sample.bin")
        );
        assert_eq!(
            TerminalAction::CopyFileName.clipboard_text(&download),
            Some("sample.bin")
        );

        let upload = snapshot(
            TransferDirection::Upload,
            TransferStatus::Completed {
                saved_path: r"C:\\Users\\user\\Downloads\\sample.bin".into(),
            },
        );
        assert_eq!(
            terminal_actions(upload.direction, &upload.status),
            [TerminalAction::CopyPath, TerminalAction::CopyFileName, TerminalAction::RevealRemote]
        );
        assert_eq!(
            TerminalAction::CopyFileName.clipboard_text(&upload),
            Some("sample.bin")
        );
    }

    #[test]
    fn copying_file_name_uses_the_saved_basename_of_a_folder_entry() {
        let mut transfer = snapshot(TransferDirection::Download, TransferStatus::Completed {
            saved_path: "/generated/received/folder/sample (1).bin".into(),
        });
        transfer.file_name = "folder/sample.bin".into();
        assert_eq!(TerminalAction::CopyFileName.clipboard_text(&transfer), Some("sample (1).bin"));
    }

    #[test]
    fn transfer_hud_only_takes_the_keyboard_on_press_and_releases_on_dismiss() {
        let mut hud = HudInput::default();
        let inside = egui::pos2(25., 20.);
        let outside = egui::pos2(500., 500.);
        let press = |pos| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default(),
        };
        hud.set_bounds(Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(120., 80.))));
        hud.update(true, &[egui::Event::PointerMoved(inside)]);
        assert!(!hud.keyboard_owned());
        hud.update(true, &[press(inside), egui::Event::PointerMoved(outside)]);
        assert!(hud.keyboard_owned());
        hud.update(true, &[press(outside)]);
        assert!(!hud.keyboard_owned());
        hud.update(true, &[press(inside)]);
        hud.update(false, &[]);
        assert!(!hud.keyboard_owned());
        hud.update(true, &[press(inside)]);
        hud.set_bounds(None);
        assert!(!hud.keyboard_owned());
    }

    #[test]
    fn failures_and_cancellations_expose_copyable_reason_text() {
        let failed = snapshot(
            TransferDirection::Upload,
            TransferStatus::Failed {
                reason: "connection reset".into(),
            },
        );
        assert_eq!(
            terminal_actions(failed.direction, &failed.status),
            [TerminalAction::CopyError]
        );
        assert_eq!(
            TerminalAction::CopyError.clipboard_text(&failed),
            Some("connection reset")
        );

        let cancelled = snapshot(
            TransferDirection::Download,
            TransferStatus::Cancelled {
                reason: "cancelled by user".into(),
            },
        );
        assert_eq!(
            terminal_actions(cancelled.direction, &cancelled.status),
            [TerminalAction::CopyReason]
        );
        assert_eq!(
            TerminalAction::CopyReason.clipboard_text(&cancelled),
            Some("cancelled by user")
        );
    }

    #[test]
    fn active_transfers_do_not_show_terminal_clipboard_actions() {
        for status in [
            TransferStatus::Queued,
            TransferStatus::Transferring,
            TransferStatus::Verifying,
        ] {
            let snapshot = snapshot(TransferDirection::Download, status);
            assert!(terminal_actions(snapshot.direction, &snapshot.status).is_empty());
        }
    }
}

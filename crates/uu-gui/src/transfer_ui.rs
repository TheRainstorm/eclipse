//! Stream window file-transfer drag-and-drop, progress HUD, remote file browser, and port-forwarding dialog.
use super::{theme, App};
use eframe::egui::{self, Align2, Color32, RichText, Vec2};
use uu_core::file_transfer::{TransferDirection, TransferStatus, TransportMode};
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
            .map_err(|_| "请输入有效的本地端口 (1-65535)".to_owned())?;
        let remote_port: u16 = self
            .remote_port
            .trim()
            .parse()
            .map_err(|_| "请输入有效的远端端口 (1-65535)".to_owned())?;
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

impl App {
    pub(super) fn open_remote_files(&mut self) {
        self.remote_files_open = true;
        self.port_forward_open = false;
        self.stream_menu.open = false;
        self.displays.menu_open = false;
        self.context.memory_mut(|m| m.close_popup());
        self.release_all_keys();
        self.release_pointer_capture(&self.context.clone());
        if let Some(handle) = self.controller.as_ref() {
            let path = self.remote_path_input.clone();
            handle.stats.file_transfer.list_remote_dir(path);
        }
        self.context.request_repaint();
    }

    pub(super) fn open_port_forward_dialog(&mut self) {
        self.port_forward_open = true;
        self.remote_files_open = false;
        self.stream_menu.open = false;
        self.displays.menu_open = false;
        self.context.memory_mut(|m| m.close_popup());
        self.release_all_keys();
        self.release_pointer_capture(&self.context.clone());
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
            painter.rect_filled(screen, 0.0, Color32::from_black_alpha(150));
            let box_rect = egui::Rect::from_center_size(screen.center(), Vec2::new(360.0, 96.0));
            painter.rect_filled(box_rect, 12.0, Color32::from_rgba_unmultiplied(24, 30, 42, 235));
            painter.rect_stroke(
                box_rect,
                12.0,
                egui::Stroke::new(2.0, theme::palette(&ctx.style().visuals).accent),
            );
            painter.text(
                box_rect.center(),
                Align2::CENTER_CENTER,
                uu_i18n::text("松开鼠标发送文件到远端"),
                egui::FontId::proportional(18.0),
                Color32::WHITE,
            );
        }

        if !dropped.is_empty() {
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
        let handle = self.controller.as_ref()?;
        if !handle.stats.file_transfer.has_visible_transfers() {
            return None;
        }
        let snapshots = handle.stats.file_transfer.snapshot();
        if snapshots.is_empty() {
            return None;
        }
        let has_active = snapshots.iter().any(|s| !s.status.is_terminal());
        if has_active {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }

        let palette = theme::palette(&ctx.style().visuals);
        let resp = egui::Area::new(egui::Id::new("stream-transfer-hud"))
            .order(egui::Order::Foreground)
            .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-16.0, -16.0))
            .show(ctx, |ui| {
                egui::Frame::window(ui.style())
                    .fill(Color32::from_rgba_unmultiplied(18, 22, 30, 236))
                    .stroke(egui::Stroke::new(1.0, Color32::from_white_alpha(28)))
                    .rounding(10.0)
                    .inner_margin(egui::Margin::same(12.0))
                    .show(ui, |ui| {
                        ui.set_width(350.0);
                        ui.horizontal(|ui| {
                            ui.strong(RichText::new(uu_i18n::text("文件传输")).color(Color32::WHITE));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let mode_label = if handle.stats.file_transfer.direct_active() {
                                    TransportMode::DirectP2p.label()
                                } else {
                                    TransportMode::DataChannel.label()
                                };
                                ui.label(
                                    RichText::new(mode_label)
                                        .small()
                                        .color(palette.success),
                                );
                            });
                        });
                        ui.add_space(6.0);
                        for snap in snapshots.iter().rev().take(4) {
                            ui.separator();
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let (dir_tag, dir_color) = match snap.direction {
                                    TransferDirection::Upload => ("↑", palette.accent),
                                    TransferDirection::Download => ("↓", palette.success),
                                };
                                ui.label(RichText::new(dir_tag).strong().color(dir_color));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&snap.file_name)
                                            .color(Color32::WHITE)
                                            .strong(),
                                    )
                                    .truncate(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if snap.status.is_terminal() {
                                            if ui.small_button("×").clicked() {
                                                handle.stats.file_transfer.dismiss(snap.transfer_id);
                                            }
                                        } else if ui.small_button(uu_i18n::text("取消")).clicked() {
                                            handle.stats.file_transfer.cancel(snap.transfer_id);
                                        }
                                    },
                                );
                            });
                            let progress = snap.progress();
                            ui.add(
                                egui::ProgressBar::new(progress)
                                    .desired_height(6.0)
                                    .fill(match snap.status {
                                        TransferStatus::Completed { .. } => palette.success,
                                        TransferStatus::Failed { .. }
                                        | TransferStatus::Cancelled { .. } => palette.danger,
                                        _ => palette.accent,
                                    }),
                            );
                            ui.horizontal(|ui| {
                                let detail = match &snap.status {
                                    TransferStatus::Queued => "排队中…".to_owned(),
                                    TransferStatus::Transferring => {
                                        let mut line = format!(
                                            "{} / {}  ·  {}",
                                            format_bytes(snap.transferred_bytes),
                                            format_bytes(snap.total_bytes),
                                            format_speed(snap.speed_bytes_per_sec)
                                        );
                                        if let Some(eta) = snap.eta_secs {
                                            line.push_str(&format!("  ·  ETA {}", format_eta(eta)));
                                        }
                                        line
                                    }
                                    TransferStatus::Verifying => "正在校验 SHA-256…".to_owned(),
                                    TransferStatus::Completed { saved_path } => {
                                        format!(
                                            "已完成 ({}) → {}",
                                            format_speed(snap.speed_bytes_per_sec),
                                            saved_path
                                        )
                                    }
                                    TransferStatus::Cancelled { reason } => {
                                        format!("已取消：{reason}")
                                    }
                                    TransferStatus::Failed { reason } => {
                                        format!("失败：{reason}")
                                    }
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(detail)
                                            .small()
                                            .color(Color32::from_gray(205)),
                                    )
                                    .wrap(),
                                );
                            });
                        }
                    });
            });
        Some(resp.response.rect)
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
                "选择本地文件发送到远端 Eclipse 安装目录的 downloads 文件夹；也可直接将文件拖入串流窗口。",
            ))
            .clicked()
        {
            let transfer_client = ft.clone();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let dialog = rfd::FileDialog::new().set_title("选择要发送到远端的文件");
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

        if ui
            .add_enabled_ui(ft_ready, |ui| {
                super::stream_menu::menu_row(
                    ui,
                    uu_i18n::text("从远端下载文件…"),
                    Some(Icon::Folder),
                    false,
                    false,
                    "",
                    false,
                )
            })
            .inner
            .on_hover_text(uu_i18n::text(
                "浏览远端设备目录并高速下载文件到本地 Eclipse 安装目录的 downloads 文件夹。",
            ))
            .clicked()
        {
            self.open_remote_files();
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
    }

    /// Render the dedicated Remote File Browser and Port Forwarding dialogs when open.
    pub(super) fn transfer_dialogs_ui(&mut self, ctx: &egui::Context) {
        if self.stream_target.is_none() || self.controller.is_none() {
            self.remote_files_open = false;
            self.port_forward_open = false;
            return;
        }
        if self.remote_files_open {
            self.remote_files_dialog_ui(ctx);
        }
        if self.port_forward_open {
            self.port_forward_dialog_ui(ctx);
        }
    }

    fn remote_files_dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(handle) = self.controller.as_ref() else {
            self.remote_files_open = false;
            return;
        };
        let ft = handle.stats.file_transfer.clone();
        let listing = ft.remote_listing();
        if listing.loading {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }

        // Sync text box when a new directory listing arrives and user isn't editing it.
        if self.remote_last_req != listing.request_id && !listing.loading {
            self.remote_last_req = listing.request_id;
            self.remote_path_input = listing.current_path.clone();
        }

        let mut open = self.remote_files_open;
        let palette = theme::palette(&ctx.style().visuals);
        let save_dir = uu_core::file_transfer::default_receive_dir();

        egui::Window::new(uu_i18n::text("从远端下载文件"))
            .id(egui::Id::new("remote-files-dialog"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(600.0)
            .default_height(440.0)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(palette.overlay)
                    .rounding(theme::RADIUS)
                    .inner_margin(14.0),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .add(theme::secondary_button(uu_i18n::text("根目录")).small())
                        .clicked()
                    {
                        self.remote_path_input.clear();
                        ft.list_remote_dir("");
                    }
                    if ui
                        .add_enabled(
                            listing.parent_path.is_some(),
                            theme::secondary_button(uu_i18n::text("上一级")).small(),
                        )
                        .clicked()
                    {
                        if let Some(parent) = listing.parent_path.clone() {
                            self.remote_path_input = parent.clone();
                            ft.list_remote_dir(parent);
                        }
                    }
                    let path_resp = ui.add(
                        theme::Input::new(&mut self.remote_path_input)
                            .hint_text(uu_i18n::text("输入远端路径，留空显示驱动器与常用目录"))
                            .desired_width((ui.available_width() - 120.0).max(160.0))
                            .compact(true),
                    );
                    let enter = path_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if enter
                        || ui
                            .add(theme::secondary_button(uu_i18n::text("前往")).small())
                            .clicked()
                    {
                        ft.list_remote_dir(self.remote_path_input.clone());
                    }
                    if ui
                        .add(theme::secondary_button(uu_i18n::text("刷新")).small())
                        .clicked()
                    {
                        ft.list_remote_dir(listing.current_path.clone());
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let mode_label = if ft.direct_active() {
                        "P2P 直连高速通道"
                    } else {
                        "DataChannel 回退通道"
                    };
                    ui.colored_label(palette.success, mode_label);
                    ui.label("·");
                    ui.weak(format!("下载保存到：{}", save_dir.display()));
                });
                ui.separator();

                if listing.loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(uu_i18n::text("正在读取远端目录…"));
                    });
                } else if let Some(err) = &listing.error {
                    ui.colored_label(palette.danger, err);
                } else if listing.entries.is_empty() {
                    ui.weak(uu_i18n::text("该目录为空"));
                } else {
                    egui::ScrollArea::vertical()
                        .max_height(310.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("remote-files-grid")
                                .num_columns(3)
                                .striped(true)
                                .spacing([12.0, 6.0])
                                .min_col_width(60.0)
                                .show(ui, |ui| {
                                    for entry in &listing.entries {
                                        if entry.is_dir {
                                            let label = format!("📁 {}", entry.name);
                                            if ui
                                                .add(
                                                    egui::Button::new(label)
                                                        .frame(false)
                                                        .truncate(),
                                                )
                                                .clicked()
                                            {
                                                self.remote_path_input = entry.path.clone();
                                                ft.list_remote_dir(entry.path.clone());
                                            }
                                            ui.weak(uu_i18n::text("文件夹"));
                                            if ui
                                                .add(
                                                    theme::secondary_button(uu_i18n::text("打开"))
                                                        .small(),
                                                )
                                                .clicked()
                                            {
                                                self.remote_path_input = entry.path.clone();
                                                ft.list_remote_dir(entry.path.clone());
                                            }
                                        } else {
                                            ui.add(
                                                egui::Label::new(format!("📄 {}", entry.name))
                                                    .truncate(),
                                            );
                                            ui.weak(format_bytes(entry.size));
                                            if ui
                                                .add(
                                                    theme::primary_button(uu_i18n::text("下载"))
                                                        .small(),
                                                )
                                                .clicked()
                                            {
                                                let _ = ft.pull_file(
                                                    entry.path.clone(),
                                                    entry.name.clone(),
                                                    entry.size,
                                                );
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                }
            });

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            open = false;
        }
        self.remote_files_open = open;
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

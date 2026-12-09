//! Stream window file-transfer drag-and-drop, progress HUD, and runtime port-forwarding controls.
use super::{theme, App};
use eframe::egui::{self, Align2, Color32, RichText, Vec2};
use uu_core::file_transfer::{TransferStatus, TransportMode};
use uu_core::port_forward::ForwardRule;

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
                        ui.set_width(340.0);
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

    /// Stream menu submenu for File Transfer.
    pub(super) fn file_transfer_menu(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.controller.as_ref() else {
            ui.weak(uu_i18n::text("尚未连接到远端设备"));
            return;
        };
        let ready = handle.stats.file_transfer.available();
        let mode_text = if !ready {
            "通道未就绪"
        } else if handle.stats.file_transfer.direct_active() {
            "P2P 直连高速通道已就绪"
        } else {
            "DataChannel 传输通道已就绪"
        };
        ui.weak(mode_text);
        ui.add_space(4.0);
        if ui
            .add_enabled(
                ready,
                theme::primary_button(uu_i18n::text("选择文件发送到远端…")),
            )
            .clicked()
        {
            let transfer_client = handle.stats.file_transfer.clone();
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
            ui.close_menu();
        }
        ui.add_space(4.0);
        ui.weak(uu_i18n::text("提示：也可直接把文件拖入串流窗口发送，接收默认保存到远端 Downloads/Eclipse/。"));
    }

    /// Stream menu submenu for Port Forwarding.
    pub(super) fn port_forward_menu(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.controller.as_ref() else {
            ui.weak(uu_i18n::text("尚未连接到远端设备"));
            return;
        };
        let pf = handle.stats.port_forward.clone();
        if !pf.available() {
            ui.weak(uu_i18n::text("端口转发通道未就绪或主机未授权"));
            return;
        }
        let running = pf.snapshots();
        if running.is_empty() {
            ui.weak(uu_i18n::text("当前没有运行中的端口转发隧道"));
        } else {
            for st in &running {
                ui.horizontal(|ui| {
                    let dot = if st.active { "●" } else { "○" };
                    let color = if st.active {
                        theme::palette(ui.visuals()).success
                    } else {
                        theme::palette(ui.visuals()).danger
                    };
                    ui.colored_label(color, dot);
                    ui.label(format!(
                        "{} (127.0.0.1:{} → :{})",
                        st.rule.display_name(),
                        st.rule.local_port,
                        st.rule.remote_port
                    ));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button(uu_i18n::text("停止")).clicked() {
                            pf.stop_rule(&st.rule.id);
                        }
                    });
                });
                if let Some(err) = &st.error {
                    ui.colored_label(theme::palette(ui.visuals()).danger, err);
                } else {
                    ui.weak(format!(
                        "连接数: {}  ↑ {}  ↓ {}",
                        st.active_connections,
                        format_bytes(st.bytes_tx),
                        format_bytes(st.bytes_rx)
                    ));
                }
            }
        }
        ui.separator();
        ui.strong(uu_i18n::text("快速开启临时转发"));
        ui.horizontal(|ui| {
            ui.label(uu_i18n::text("本地"));
            ui.add_sized(
                [64.0, 24.0],
                theme::Input::new(&mut self.forward_draft.local_port).hint_text("8080"),
            );
            ui.label("→ 远端");
            ui.add_sized(
                [64.0, 24.0],
                theme::Input::new(&mut self.forward_draft.remote_port).hint_text("8080"),
            );
            if ui
                .add(theme::secondary_button(uu_i18n::text("开启")).small())
                .clicked()
            {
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
        });
        if !self.forward_draft.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.forward_draft.error);
        }
    }
}

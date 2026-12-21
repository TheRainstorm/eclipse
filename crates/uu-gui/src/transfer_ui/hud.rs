//! Corner transfer panel shared by live streams and the generated test fixture.
use super::{
    format_bytes, format_eta, format_speed, terminal_actions_ui, theme, TransferDirection,
    TransferSnapshot, TransferStatus, TransportMode,
};
use eframe::egui::{self, Align2, Color32, RichText, Vec2};

/// Render the same bounded view for a live controller and for the isolated
/// developer fixture. Only the controller that supplied this list gets actions.
pub(crate) fn transfer_panel(
    ctx: &egui::Context,
    client: &uu_core::file_transfer::Client,
    snapshots: &[TransferSnapshot],
) -> egui::Rect {
    let palette = theme::palette(&ctx.style().visuals);
    let screen = ctx.screen_rect().size();
    egui::Area::new(egui::Id::new("stream-transfer-hud"))
        .order(egui::Order::Foreground)
        .anchor(Align2::RIGHT_BOTTOM, Vec2::splat(-12.))
        .show(ctx, |ui| {
            let background = palette.card;
            egui::Frame::window(ui.style())
                .fill(Color32::from_rgba_unmultiplied(
                    background.r(),
                    background.g(),
                    background.b(),
                    248,
                ))
                .stroke(egui::Stroke::new(1., palette.border))
                .rounding(12.)
                .inner_margin(14.)
                .show(ui, |ui| {
                    ui.set_width((screen.x - 54.).clamp(120., 380.));
                    // An anchored Area inherits its previous height. Let the
                    // list grow when a transfer finishes and gains actions.
                    ui.set_max_height((screen.y - 54.).max(110.));
                    ui.horizontal_wrapped(|ui| {
                        theme::section_title(ui, uu_i18n::text("文件传输"));
                        let mode = if client.direct_active() {
                            TransportMode::DirectP2p
                        } else {
                            TransportMode::DataChannel
                        };
                        theme::pill(ui, mode.label(), theme::Tone::Info);
                        if snapshots.iter().any(|s| s.status.is_terminal())
                            && ui
                                .add(theme::ghost_button(uu_i18n::text("清除已结束")).small())
                                .clicked()
                        {
                            client.dismiss_finished();
                            ctx.request_repaint();
                        }
                    });
                    egui::ScrollArea::vertical()
                        .id_salt("transfer-history")
                        .max_height((screen.y - 134.).clamp(72., 520.))
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            // Keep the existing four-item render bound on a live video surface.
                            for snap in snapshots.iter().rev().take(4) {
                                ui.push_id(snap.transfer_id, |ui| transfer_row(ui, client, snap));
                            }
                        });
                });
        })
        .response
        .rect
}

fn transfer_row(
    ui: &mut egui::Ui,
    client: &uu_core::file_transfer::Client,
    snap: &TransferSnapshot,
) {
    let p = theme::palette(ui.visuals());
    let terminal = snap.status.is_terminal();
    let color = match snap.status {
        TransferStatus::Completed { .. } => p.success,
        TransferStatus::Failed { .. } => p.danger,
        TransferStatus::Cancelled { .. } => p.muted,
        _ => p.primary,
    };
    ui.separator();
    // Reserve the action first so a long filename never pushes it outside the HUD.
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 30.),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            if terminal {
                if ui
                    .add(theme::ghost_button("×").small())
                    .on_hover_text(uu_i18n::text("关闭"))
                    .clicked()
                {
                    client.dismiss(snap.transfer_id);
                }
            } else if ui
                .add(theme::ghost_button(uu_i18n::text("取消")).small())
                .clicked()
            {
                client.cancel(snap.transfer_id);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let (arrow, ink) = match snap.direction {
                    TransferDirection::Upload => ("↑", p.accent),
                    TransferDirection::Download => ("↓", p.success),
                };
                ui.label(RichText::new(arrow).size(18.).color(ink));
                ui.add(
                    egui::Label::new(
                        RichText::new(&snap.file_name)
                            .font(theme::bold_font(ui, 14.5))
                            .color(p.text),
                    )
                    .truncate()
                    .selectable(true),
                )
                .on_hover_text(&snap.file_name);
            });
        },
    );
    if !terminal {
        ui.add(
            egui::ProgressBar::new(snap.progress())
                .desired_height(6.)
                .fill(color),
        );
    }
    let detail = match &snap.status {
        TransferStatus::Queued => "排队中…".to_owned(),
        TransferStatus::Transferring => {
            let mut line = format!(
                "{:.0}%  ·  {} / {}  ·  {}",
                snap.progress() * 100.,
                format_bytes(snap.transferred_bytes),
                format_bytes(snap.total_bytes),
                format_speed(snap.speed_bytes_per_sec)
            );
            if let Some(eta) = snap.eta_secs {
                line.push_str(&format!("  ·  剩余 {}", format_eta(eta)));
            }
            line
        }
        TransferStatus::Verifying => "正在校验 SHA-256…".to_owned(),
        TransferStatus::Completed { .. } => format!(
            "已完成 · {} · {}",
            format_bytes(snap.total_bytes),
            format_speed(snap.speed_bytes_per_sec)
        ),
        TransferStatus::Cancelled { .. } => "已取消".into(),
        TransferStatus::Failed { .. } => uu_i18n::text("失败").into(),
    };
    ui.add(
        egui::Label::new(
            RichText::new(detail)
                .size(theme::FONT_META)
                .color(if terminal { color } else { p.text }),
        )
        .wrap()
        .selectable(true),
    );
    match &snap.status {
        TransferStatus::Completed { saved_path } => {
            ui.add(
                egui::Label::new(
                    RichText::new(saved_path)
                        .size(theme::FONT_META)
                        .color(p.muted),
                )
                .wrap()
                .selectable(true),
            );
        }
        TransferStatus::Failed { reason } | TransferStatus::Cancelled { reason } => {
            ui.add(
                egui::Label::new(RichText::new(reason).size(theme::FONT_META).color(color))
                    .wrap()
                    .selectable(true),
            );
        }
        _ => {}
    }
    terminal_actions_ui(ui, client, snap);
}

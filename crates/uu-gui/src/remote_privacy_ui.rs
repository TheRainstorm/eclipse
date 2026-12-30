//! The switch represents this session's request. A second session may keep the host effect active.
use crate::theme;
use eframe::egui;
use uu_core::remote_privacy::{Kind, Snapshot};
use uu_i18n::text;

struct PrivacyRow {
    owned: bool,
    enabled: bool,
    hint: &'static str,
    state_note: Option<&'static str>,
}

impl PrivacyRow {
    fn from(snapshot: &Snapshot, kind: Kind) -> Self {
        let state = snapshot.status.unwrap_or_default();
        let owned = state.owned(kind);
        let supported = state.supported(kind);
        let active = match kind {
            Kind::Screen => state.screen_active,
            Kind::Speaker => state.mute_active,
            Kind::Input => state.input_active,
        };
        let hint = if snapshot.status.is_none() {
            "当前连接未提供远端隐私控制"
        } else if !supported && !owned {
            "被控端不支持这项隐私功能"
        } else if snapshot.busy {
            "正在等待被控端确认"
        } else if !state.can_change && !owned {
            "当前会话无权启用远端隐私设置"
        } else if active && !owned {
            "其他会话已启用此功能。开启后，本次会话也会保持该状态。"
        } else {
            match kind {
                Kind::Screen => {
                    "遮蔽被控端物理显示器，控制端继续显示串流画面。断开后释放本次请求。"
                }
                Kind::Speaker => "静音被控端扬声器，控制端继续播放串流声音。断开后释放本次请求。",
                Kind::Input => "屏蔽被控端物理键盘和鼠标输入，防止现场误触；被控端可随时按 Ctrl+Alt+Esc 或 Ctrl+Alt+Del 恢复，断开串流后自动恢复。",
            }
        };
        Self {
            owned,
            enabled: !snapshot.busy && state.permits(kind, !owned),
            state_note: match (owned, active) {
                (false, true) => Some("其他会话已启用"),
                (true, false) => Some("本次请求仍在，主机效果已停止。可关闭后重试。"),
                _ => None,
            },
            hint,
        }
    }
}

impl crate::App {
    pub(super) fn remote_privacy_menu(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.controller.as_ref() else {
            return;
        };
        let privacy = &handle.stats.remote_privacy;
        privacy.refresh();
        let snapshot = privacy.snapshot();
        let c = crate::stream_menu::cc_colors_from_ui(ui);
        for (idx, (kind, label)) in [
            (Kind::Screen, "被控端屏幕黑屏"),
            (Kind::Speaker, "被控端扬声器静音"),
            (Kind::Input, "禁用被控端本地键鼠"),
        ]
        .into_iter()
        .enumerate()
        {
            crate::stream_menu::cc_hairline(ui, &c);
            let row = PrivacyRow::from(&snapshot, kind);
            let selected = row.owned;
            let resp = crate::stream_menu::cc_toggle_row(
                ui,
                &c,
                ("cc-privacy", idx),
                text(label),
                "",
                selected,
                row.enabled,
            )
            .on_disabled_hover_text(text(row.hint))
            .on_hover_text(text(row.hint));
            if let Some(note) = row.state_note {
                ui.add(egui::Label::new(egui::RichText::new(text(note)).size(10.5).color(c.muted)).wrap());
            } else if kind == Kind::Speaker
                && self.preferences.remote_privacy.mute_speakers
                && !row.owned
                && snapshot.status.is_some_and(|s| !s.supported(kind))
            {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text("被控端未提供保留串流声音的外放静音，本次已跳过。"))
                            .size(10.5)
                            .color(c.muted),
                    )
                    .wrap(),
                );
            }
            if resp.clicked() {
                let next = !selected;
                match privacy.set(kind, next) {
                    Ok(()) => self.preferences.remote_privacy.set(kind, next),
                    Err(error) => self
                        .native_ui
                        .feedback
                        .error(crate::ui_feedback::Scope::Stream, error.to_string()),
                }
            }
        }
        if let Some(error) = snapshot.error {
            ui.add_space(4.0);
            ui.colored_label(theme::palette(ui.visuals()).warning, error);
        }
        let interval = if snapshot.busy { 100 } else { 2000 };
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(interval));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::remote_privacy::Status;
    #[test]
    fn controls_follow_independent_host_acknowledgements_and_session_ownership() {
        let mut snapshot = Snapshot {
            status: None,
            busy: false,
            error: None,
        };
        assert!(!PrivacyRow::from(&snapshot, Kind::Screen).enabled);
        snapshot.status = Some(Status {
            can_change: true,
            screen_supported: true,
            mute_supported: false,
            screen_active: true,
            ..Status::default()
        });
        let screen = PrivacyRow::from(&snapshot, Kind::Screen);
        assert!(screen.enabled && !screen.owned && screen.state_note == Some("其他会话已启用"));
        assert!(!PrivacyRow::from(&snapshot, Kind::Speaker).enabled);
        let state = snapshot.status.as_mut().unwrap();
        state.screen_owned = true;
        state.can_change = false;
        state.mute_supported = true;
        let screen = PrivacyRow::from(&snapshot, Kind::Screen);
        assert!(screen.enabled && screen.owned && screen.state_note.is_none());
        assert!(!PrivacyRow::from(&snapshot, Kind::Speaker).enabled);
        let state = snapshot.status.as_mut().unwrap();
        state.screen_active = false;
        state.screen_supported = false;
        let screen = PrivacyRow::from(&snapshot, Kind::Screen);
        assert!(screen.enabled && screen.state_note.is_some());
        snapshot.busy = true;
        assert!(!PrivacyRow::from(&snapshot, Kind::Screen).enabled);
    }
}

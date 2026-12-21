//! Shared service health, visible before the per-server assistance controls.
//! Status comes from the live host, never from the editable connection draft.
use super::{endpoint, Names};
use crate::theme::{self, Tone};
use eframe::egui;
use uu_core::{
    device_internet::EndpointStatus,
    host_runtime::{EndpointIdentity, EndpointSnapshot},
};
use uu_i18n::text;
use uu_plugin_sdk::ui::{self as icons, Icon};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    #[cfg(windows)]
    Checking,
    #[cfg(windows)]
    Missing,
    #[cfg(windows)]
    Updating,
    #[cfg(windows)]
    OtherProfile,
    Starting,
    Stopping,
    Stopped,
    NotReady,
    Partial,
    Online,
}

fn usable(status: &EndpointStatus) -> bool {
    matches!(
        status,
        EndpointStatus::Ready | EndpointStatus::Authenticating | EndpointStatus::Streaming
    )
}

impl State {
    /// An installed service publishes readiness separately from its detailed
    /// endpoint query. Never infer readiness from an older endpoint snapshot.
    pub(crate) fn running(ready: bool, entries: &[EndpointSnapshot]) -> Self {
        if !ready {
            if entries
                .iter()
                .any(|e| matches!(e.status, EndpointStatus::Starting))
            {
                Self::Starting
            } else {
                Self::NotReady
            }
        } else if entries
            .iter()
            .any(|e| matches!(e.status, EndpointStatus::Error(_) | EndpointStatus::Stopped))
        {
            Self::Partial
        } else {
            Self::Online
        }
    }

    pub(crate) fn foreground(running: bool, stopping: bool, entries: &[EndpointSnapshot]) -> Self {
        if stopping {
            return Self::Stopping;
        }
        if !running {
            return Self::Stopped;
        }
        if entries.is_empty() {
            return Self::Starting;
        }
        Self::running(entries.iter().any(|e| usable(&e.status)), entries)
    }

    pub(crate) fn label(self) -> &'static str {
        text(match self {
            #[cfg(windows)]
            Self::Checking => "检查中",
            #[cfg(windows)]
            Self::Missing => "未安装",
            #[cfg(windows)]
            Self::Updating => "正在更新服务",
            #[cfg(windows)]
            Self::OtherProfile => "其他配置",
            Self::Starting => "启动中",
            Self::Stopping => "停止中",
            Self::Stopped => "已停止",
            Self::NotReady => "未就绪",
            Self::Partial => "在线 · 部分异常",
            Self::Online => "在线",
        })
    }

    pub(crate) fn tone(self) -> Tone {
        match self {
            Self::Online => Tone::Success,
            Self::NotReady => Tone::Danger,
            Self::Stopped => Tone::Neutral,
            #[cfg(windows)]
            Self::Missing => Tone::Neutral,
            #[cfg(windows)]
            Self::Checking | Self::Updating => Tone::Info,
            _ => Tone::Warning,
        }
    }
}

pub(crate) struct Summary {
    pub state: State,
    available: Option<(usize, usize)>,
    sessions: Option<usize>,
    service_label: Option<String>,
}

impl Summary {
    pub(crate) fn new(
        state: State,
        endpoints: Option<&[EndpointSnapshot]>,
        sessions: Option<usize>,
    ) -> Self {
        let available = endpoints.filter(|list| !list.is_empty()).map(|list| {
            (
                list.iter().filter(|e| usable(&e.status)).count(),
                list.len(),
            )
        });
        Self {
            state,
            available,
            sessions,
            service_label: Some(concat!("v", env!("CARGO_PKG_VERSION")).into()),
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn service_label(mut self, label: Option<String>) -> Self {
        self.service_label = label;
        self
    }

    fn detail(&self) -> String {
        let mut details = Vec::new();
        if let Some((ready, total)) = self.available {
            details.push(uu_i18n::format!("连接入口 {ready}/{total} 可用"));
        }
        if let Some(count) = self.sessions {
            details.push(uu_i18n::format!("{} 个会话", count));
        }
        if details.is_empty() {
            return text(match self.state {
                State::Stopped => "启动服务后可接受连接",
                State::Starting => "正在准备连接入口…",
                State::Stopping => "正在关闭连接入口…",
                State::NotReady => "后台服务未启动或尚未就绪",
                #[cfg(windows)]
                State::Checking => "正在读取主机服务…",
                #[cfg(windows)]
                State::Missing => "启用服务后可接受连接",
                #[cfg(windows)]
                State::OtherProfile => "请在对应的程序中管理服务",
                #[cfg(windows)]
                State::Updating => "正在完成更新…",
                _ => "正在读取连接状态…",
            })
            .into();
        }
        details.join("  ·  ")
    }

    fn identity(&self, ui: &mut egui::Ui) {
        let palette = *theme::palette(ui.visuals());
        let (fg, bg) = palette.status(self.state.tone());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(42., 42.), egui::Sense::hover());
            ui.painter().rect_filled(rect, 12., bg);
            icons::icon(ui.painter(), rect, Icon::Desktop, fg);
            let dot = rect.right_bottom() - egui::vec2(4., 4.);
            ui.painter().circle_filled(dot, 6.5, palette.card);
            ui.painter().circle_filled(dot, 4.5, fg);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.;
                    ui.label(
                        egui::RichText::new(text("Eclipse 服务"))
                            .font(theme::bold_font(ui, 18.))
                            .color(palette.text),
                    );
                    theme::pill(ui, self.state.label(), self.state.tone());
                    if let Some(label) = self.service_label.as_deref() {
                        ui.weak(label);
                    }
                });
                ui.label(
                    egui::RichText::new(self.detail())
                        .size(13.)
                        .color(palette.muted),
                );
            });
        });
    }

    /// Host-specific actions retain their original confirmation and busy gates.
    pub(crate) fn header(
        &self,
        ui: &mut egui::Ui,
        controls: impl FnOnce(&mut egui::Ui),
    ) -> egui::Response {
        let width = ui.available_width();
        let rtl = egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true);
        let required = if self.state == State::Partial {
            532.
        } else {
            470.
        };
        if width >= required {
            ui.horizontal(|ui| {
                let identity = ui.allocate_ui_with_layout(
                    egui::vec2(width - 242., 48.),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(width - 242.);
                        self.identity(ui);
                    },
                );
                ui.with_layout(rtl, controls);
                identity.response
            })
            .inner
        } else {
            let identity = ui.scope(|ui| self.identity(ui));
            ui.add_space(4.);
            ui.allocate_ui_with_layout(egui::vec2(width, 34.), rtl, controls);
            identity.response
        }
    }
}

fn rank(identity: &EndpointIdentity) -> u8 {
    match identity {
        EndpointIdentity::Ip => 0,
        EndpointIdentity::Tailscale => 1,
        EndpointIdentity::Server { .. } => 1,
        EndpointIdentity::CommunityMesh => 2,
        EndpointIdentity::Plugin { .. } => 3,
    }
}

/// The short name is for presentation only. The action always returns the
/// exact runtime identity, including the selected account endpoint.
pub(crate) fn entrances(
    ui: &mut egui::Ui,
    entries: &[EndpointSnapshot],
    names: &Names,
    enabled: bool,
) -> Option<EndpointIdentity> {
    if entries.is_empty() {
        return None;
    }
    let mut sorted: Vec<_> = entries.iter().collect();
    sorted.sort_by_key(|e| rank(&e.identity));
    let mut reconnect = None;
    ui.add_space(6.);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8., 6.);
        let capacity = (((ui.available_width() + 8.) / 232.).floor() as usize).clamp(1, 4);
        // Use two balanced rows instead of leaving one entrance by itself.
        let columns = sorted.len().div_ceil(sorted.len().div_ceil(capacity));
        for row in sorted.chunks(columns) {
            ui.columns(columns, |cells| {
                for (item, cell) in row.iter().zip(cells.iter_mut()) {
                    let clicked = match &item.identity {
                        EndpointIdentity::Server { id, address } => {
                            cell.push_id((id, address), |ui| entrance(ui, item, names, enabled))
                                .inner
                        }
                        _ => entrance(cell, item, names, enabled),
                    };
                    if clicked {
                        reconnect = Some(item.identity.clone());
                    }
                }
            });
        }
    });
    reconnect
}

fn entrance(ui: &mut egui::Ui, item: &EndpointSnapshot, names: &Names, enabled: bool) -> bool {
    let p = *theme::palette(ui.visuals());
    let (color, background) = p.status(endpoint::tone(&item.status));
    let failed = matches!(item.status, EndpointStatus::Error(_));
    let (icon, name) = match &item.identity {
        EndpointIdentity::Ip => (Icon::Desktop, text("IP 直连").to_owned()),
        EndpointIdentity::Tailscale => (Icon::Globe, "Tailscale".into()),
        EndpointIdentity::CommunityMesh => (Icon::Globe, text("社区网络").to_owned()),
        EndpointIdentity::Server { address, .. } => {
            (Icon::Globe, super::display_name(names, address))
        }
        EndpointIdentity::Plugin { .. } => (Icon::Extension, item.name.clone()),
    };
    let label = match &item.status {
        EndpointStatus::Ready => text("可连接"),
        EndpointStatus::Starting => text("连接中"),
        EndpointStatus::Streaming => text("正在串流"),
        EndpointStatus::Authenticating => text("验证中"),
        EndpointStatus::Error(_) => text("连接失败"),
        EndpointStatus::Stopped => text("已停止"),
    };
    let mut reconnect = false;
    let response = egui::Frame::none()
        .fill(if failed { background } else { p.base })
        .rounding(8.)
        .inner_margin(egui::Margin::symmetric(9., 4.))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 30.),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 5.;
                    if matches!(item.identity, EndpointIdentity::Server { .. }) {
                        let can_reconnect = enabled
                            && !matches!(
                                item.status,
                                EndpointStatus::Starting | EndpointStatus::Stopped
                            );
                        let r = ui.add_enabled(
                            can_reconnect,
                            egui::Button::new("")
                                .frame(false)
                                .min_size(egui::Vec2::splat(26.)),
                        );
                        #[cfg(test)]
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(egui::Id::new(("reconnect-entrance", &item.name)), r.rect)
                        });
                        icons::ghost_background(ui, &r, false);
                        icons::icon(
                            ui.painter(),
                            r.rect,
                            Icon::Refresh,
                            ui.style().interact(&r).fg_stroke.color,
                        );
                        r.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                can_reconnect,
                                text("重新上线"),
                            )
                        });
                        reconnect = r
                            .on_hover_text(text(
                                "仅重连这个 TURN 入口。正在使用它的串流结束后生效。",
                            ))
                            .clicked();
                    }
                    ui.label(egui::RichText::new(label).size(12.5).color(color));
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let title = egui::RichText::new(name).size(13.5);
                        let label_width = egui::WidgetText::from(title.clone())
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Body,
                            )
                            .size()
                            .x;
                        // Keep the address and failure state readable before the decorative icon.
                        if label_width + 18. + ui.spacing().item_spacing.x <= ui.available_width() {
                            let (rect, _) = ui
                                .allocate_exact_size(egui::Vec2::splat(18.), egui::Sense::hover());
                            icons::icon(ui.painter(), rect, icon, p.muted);
                        }
                        ui.add(egui::Label::new(title).truncate());
                    });
                },
            );
        })
        .response;
    response.on_hover_ui(|ui| {
        ui.strong(endpoint::name(item, names));
        if let EndpointStatus::Error(message) = &item.status {
            ui.colored_label(p.danger, message);
        } else {
            ui.weak(item.status.label());
        }
    });
    reconnect
}
#[cfg(test)]
mod tests {
    use super::*;

    fn server(id: &str, status: EndpointStatus) -> EndpointSnapshot {
        EndpointSnapshot {
            identity: EndpointIdentity::Server {
                id: id.to_owned(),
                address: format!(
                    "wss://203.0.113.10:9443/v1/signal?account={}",
                    id.repeat(64)
                ),
            },
            name: format!("server-{id}"),
            status,
        }
    }

    #[test]
    fn service_health_distinguishes_readiness_and_degraded_entrances() {
        let mut entries = vec![server("a", EndpointStatus::Starting)];
        assert_eq!(State::foreground(false, false, &entries), State::Stopped);
        assert_eq!(State::foreground(true, true, &entries), State::Stopping);
        assert_eq!(State::foreground(true, false, &entries), State::Starting);
        entries[0].status = EndpointStatus::Error("ready".into());
        assert_eq!(State::foreground(true, false, &entries), State::NotReady);
        entries.push(server("b", EndpointStatus::Ready));
        let state = State::foreground(true, false, &entries);
        assert_eq!(state, State::Partial);
        let summary = Summary::new(state, Some(&entries), Some(2));
        assert_eq!(summary.available, Some((1, 2)));
        assert!(summary.detail().contains("1/2"));
        entries[0].status = EndpointStatus::Streaming;
        assert_eq!(State::foreground(true, false, &entries), State::Online);
        assert_eq!(State::running(false, &entries), State::NotReady);
        assert_eq!(State::running(true, &[]), State::Online);
    }

    #[test]
    fn service_overview_shows_status_actions_and_entrances_without_expansion() {
        let entries = vec![
            server("a", EndpointStatus::Error("offline".into())),
            EndpointSnapshot {
                identity: EndpointIdentity::Ip,
                name: "IP".into(),
                status: EndpointStatus::Ready,
            },
        ];
        let summary = Summary::new(State::Partial, Some(&entries), Some(1))
            .service_label(Some("v1.2.3-rc1".into()));
        for width in [320., 480., 532., 550., 640., 930.] {
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 500.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let right = ui.max_rect().right();
                        summary.header(ui, |ui| {
                            let _ = icons::icon_menu(ui, Icon::More, text("防火墙工具"), |_| {});
                            ui.add(theme::secondary_button(text("停止服务")));
                            ui.add(theme::secondary_button(text("重新部署服务")));
                        });
                        assert!(entrances(ui, &entries, &Names::new(), true).is_none());
                        assert!(ui.min_rect().right() <= right + 1., "overflow at {width}");
                    });
                },
            );
            let mut labels = vec![];
            fn visit(shape: &egui::Shape, labels: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => {
                        assert!(!t.galley.elided, "unexpectedly elided {}", t.galley.text());
                        labels.push(t.galley.text().into());
                    }
                    egui::Shape::Vec(more) => more.iter().for_each(|s| visit(s, labels)),
                    _ => {}
                }
            }
            for shape in &output.shapes {
                visit(&shape.shape, &mut labels);
            }
            for expected in [
                "Eclipse 服务",
                "v1.2.3-rc1",
                "在线 · 部分异常",
                "重新部署服务",
                "停止服务",
                "可连接",
                "连接失败",
                "IP 直连",
                "203.0.113.10:9443",
            ] {
                assert!(
                    labels.iter().any(|l| l == text(expected)),
                    "missing {expected} at {width}: {labels:?}"
                );
            }
            assert!(!labels.iter().any(|s| s.contains("?account=")));
        }
    }

    #[test]
    fn service_reconnect_uses_the_displayed_runtime_identity_and_respects_disable() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let rows = [
            server("a", EndpointStatus::Ready),
            server("b", EndpointStatus::Error("offline".into())),
        ];
        let draw = |events, enabled| {
            let mut action = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600., 250.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        action = entrances(ui, &rows, &Names::new(), enabled);
                    });
                },
            );
            action
        };
        for enabled in [false, true] {
            draw(vec![], enabled);
            let pos = ctx
                .data(|d| {
                    d.get_temp::<egui::Rect>(egui::Id::new(("reconnect-entrance", "server-b")))
                })
                .unwrap()
                .center();
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            draw(vec![egui::Event::PointerMoved(pos), button(true)], enabled);
            assert_eq!(
                draw(vec![button(false)], enabled),
                enabled.then(|| rows[1].identity.clone())
            );
        }
    }
}

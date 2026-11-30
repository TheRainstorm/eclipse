//! Explicit connection-details dialog, separate from the stream HUD.
use eframe::egui::{self, RichText};
use uu_core::connection_info::{Endpoint, Kind, Snapshot};

fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Interface => uu_i18n::text("网卡地址"),
        Kind::StunMapping => uu_i18n::text("STUN 映射"),
        Kind::PeerMapping => uu_i18n::text("对端观测"),
        Kind::Relay => uu_i18n::text("TURN 中继"),
    }
}
fn socket_label(ui: &mut egui::Ui, address: std::net::SocketAddr) {
    let mut layout = egui::text::LayoutJob::simple_singleline(
        address.to_string(),
        egui::TextStyle::Monospace.resolve(ui.style()),
        ui.visuals().text_color(),
    );
    layout.wrap.break_anywhere = true;
    ui.add(egui::Label::new(layout).wrap().selectable(true));
}
fn address(ui: &mut egui::Ui, endpoint: &Endpoint) {
    socket_label(ui, endpoint.address);
    ui.weak(format!(
        "{} · {}",
        kind_label(endpoint.kind),
        endpoint.protocol.to_uppercase()
    ));
}
fn list(ui: &mut egui::Ui, candidates: &[Endpoint], kinds: &[Kind], empty: &str) {
    let mut matches = candidates
        .iter()
        .filter(|v| kinds.contains(&v.kind))
        .peekable();
    if matches.peek().is_none() {
        ui.weak(uu_i18n::text(empty));
    }
    for endpoint in matches {
        address(ui, endpoint);
    }
}
fn peer(ui: &mut egui::Ui, local: bool, snapshot: &Snapshot) {
    let (candidates, selected) = if local {
        (
            &snapshot.local,
            snapshot.selected.as_ref().map(|p| &p.local),
        )
    } else {
        (
            &snapshot.remote,
            snapshot.selected.as_ref().map(|p| &p.remote),
        )
    };
    ui.strong(uu_i18n::text(if local {
        "本机（控制端）"
    } else {
        "远端（被控端）"
    }));
    ui.label(uu_i18n::text("实际使用的端点"));
    if let Some(endpoint) = selected {
        address(ui, endpoint);
    } else {
        ui.weak(uu_i18n::text("尚未选中"));
    }
    if let Some(base) = selected.and_then(|v| v.base) {
        ui.label(uu_i18n::text("当前端点关联地址"));
        socket_label(ui, base);
    }
    ui.separator();
    ui.label(uu_i18n::text("内网 / 网卡候选"));
    list(
        ui,
        candidates,
        &[Kind::Interface],
        if local {
            "未收到网卡地址"
        } else {
            "对端未提供网卡地址"
        },
    );
    ui.add_space(6.);
    ui.label(uu_i18n::text("公网 / 映射候选"));
    list(
        ui,
        candidates,
        &[Kind::StunMapping, Kind::PeerMapping],
        if local {
            "未发现 STUN 或对端观测映射"
        } else {
            "未收到 STUN 或对端观测映射"
        },
    );
    if candidates.iter().any(|c| c.kind == Kind::Relay) {
        ui.add_space(6.);
        ui.label(uu_i18n::text("中继候选"));
        list(ui, candidates, &[Kind::Relay], "无");
    }
}
fn contents(ui: &mut egui::Ui, snapshot: &Snapshot) {
    ui.horizontal_wrapped(|ui| {
        ui.strong(&snapshot.service);
        if let Some(path) = &snapshot.selected {
            ui.colored_label(
                super::theme::palette(ui.visuals()).accent,
                uu_i18n::text(if path.relayed() {
                    "媒体路径：中继"
                } else {
                    "媒体路径：直连"
                }),
            );
        } else {
            ui.label(uu_i18n::text("媒体路径：等待 ICE 选路"));
        }
        ui.label(uu_i18n::format!(
            "连接 {} · ICE {}",
            snapshot.peer_state,
            snapshot.ice_state
        ));
    });
    ui.separator();
    if ui.available_width() >= 480. {
        ui.columns(2, |cols| {
            peer(&mut cols[0], true, snapshot);
            peer(&mut cols[1], false, snapshot);
        });
    } else {
        peer(ui, true, snapshot);
        ui.separator();
        peer(ui, false, snapshot);
    }
    ui.separator();
    ui.weak(uu_i18n::text("候选地址用于尝试连接；顶部实际端点才是当前媒体使用的路径。映射地址可能仍属于上级内网，未发现映射不表示连接失败。"));
    ui.weak(uu_i18n::text("网卡候选也可能含公网 IPv6；中继端点属于 TURN 服务器。这里显示的是媒体端点，不是信令服务器地址。"));
}
pub(super) fn show(ctx: &egui::Context, open: &mut bool, snapshot: &Snapshot) {
    let bounds = ctx.screen_rect().shrink(4.);
    let style = ctx.style();
    let frame = egui::Frame::window(&style)
        .fill(super::theme::palette(&style.visuals).overlay)
        .rounding(super::theme::RADIUS)
        .inner_margin(8.);
    let title = RichText::new(uu_i18n::text("连接详情")).heading();
    let title_height =
        ctx.fonts(|fonts| title.font_height(fonts, &style)) + frame.inner_margin.sum().y;
    let max = (bounds.size() - frame.total_margin().sum() - egui::vec2(0., title_height + 2.))
        .max(egui::Vec2::splat(1.));
    let mut close = false;
    egui::Window::new(title)
        .id("stream-connection-details".into())
        .open(open)
        .collapsible(false)
        .resizable(true)
        .constrain_to(bounds)
        .frame(frame)
        .min_size(max.min(egui::vec2(220., 76.)))
        .max_size(max)
        .default_size(max.min(egui::vec2(780., 520.)))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            // Lay out the fixed actions first; all variable-height content uses the remaining space.
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.horizontal_wrapped(|ui| {
                    close = ui
                        .add(crate::theme::secondary_button(uu_i18n::text("关闭")))
                        .clicked();
                    if ui
                        .add(crate::theme::secondary_button(uu_i18n::text(
                            "复制连接信息",
                        )))
                        .clicked()
                    {
                        ui.ctx().copy_text(snapshot.copy_text());
                    }
                });
                ui.separator();
                let available = ui.available_size().max(egui::Vec2::splat(1.));
                ui.allocate_ui_with_layout(
                    available,
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("stream-endpoint-scroll")
                            .min_scrolled_height(0.)
                            .max_height(available.y)
                            .auto_shrink([false, false])
                            .show(ui, |ui| contents(ui, snapshot));
                    },
                );
            });
        });
    if close || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        *open = false;
    }
    ctx.request_repaint_after(std::time::Duration::from_secs(1));
}

impl super::App {
    pub(super) fn open_connection_details(&mut self) {
        self.connection_details_open = true;
        self.stream_menu.open = false;
        self.displays.menu_open = false;
        self.context.memory_mut(|m| m.close_popup());
        self.release_all_keys();
        self.release_pointer_capture(&self.context.clone());
        self.context.request_repaint();
    }
    pub(super) fn connection_details_ui(&mut self, ctx: &egui::Context) {
        if !self.connection_details_open {
            return;
        }
        if self.stream_target.is_none() {
            self.connection_details_open = false;
            return;
        }
        let snapshot = self
            .controller
            .as_ref()
            .map(|h| h.stats.connection.request())
            .unwrap_or_default();
        show(ctx, &mut self.connection_details_open, &snapshot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, out)
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for shape in shapes {
            collect(&shape.shape, &mut out);
        }
        out
    }
    #[test]
    fn short_viewports_keep_the_footer_visible_and_all_candidates_scrollable() {
        let candidate = |port| Endpoint {
            address: std::net::SocketAddr::new(
                "2001:db8:aaaa:bbbb:cccc:dddd:eeee:ffff".parse().unwrap(),
                port,
            ),
            protocol: "udp".into(),
            kind: Kind::PeerMapping,
            base: None,
        };
        let last = candidate(49041);
        let snapshot = Snapshot {
            service: "TURN".into(),
            local: (49000..49012).map(candidate).collect(),
            remote: (49012..=49041).map(candidate).collect(),
            ..Default::default()
        };
        for (size, scale) in [
            ((1360., 812.), 1.25),
            ((640., 360.), 1.5),
            ((320., 180.), 1.),
        ] {
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx);
            // egui lays out in logical points, including when desktop scaling reduces the viewport.
            let viewport = egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(size.0 as f32, size.1 as f32) / scale,
            );
            let mut open = true;
            let mut close_rect = None;
            let mut last_visible = false;
            for frame in 0..100 {
                let mut events = vec![];
                if frame >= 5 {
                    events.push(egui::Event::PointerMoved(viewport.center()));
                    events.push(egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0., -150.),
                        modifiers: Default::default(),
                    });
                }
                let out = ctx.run(
                    egui::RawInput {
                        time: Some(frame as f64 / 60.),
                        screen_rect: Some(viewport),
                        events,
                        ..Default::default()
                    },
                    |ctx| show(ctx, &mut open, &snapshot),
                );
                if frame < 4 {
                    continue;
                }
                for sh in out.shapes {
                    if let egui::Shape::Text(t) = &sh.shape {
                        let rect = egui::Rect::from_min_size(t.pos, t.galley.size());
                        let visible =
                            viewport.contains_rect(rect) && sh.clip_rect.contains_rect(rect);
                        if t.galley.text() == "关闭" {
                            assert!(visible, "footer outside {viewport:?}: {rect:?}");
                            if let Some(old) = close_rect {
                                assert_eq!(old, rect, "footer moved with scrolling");
                            }
                            close_rect = Some(rect);
                        }
                        if t.galley.text() == last.address.to_string() {
                            last_visible |= visible;
                        }
                    }
                }
            }
            assert!(
                last_visible,
                "last IPv6 endpoint not reachable at {viewport:?}"
            );
            let pos = close_rect.expect("missing footer").center();
            for pressed in [true, false] {
                let events = vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ];
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(viewport),
                        events,
                        ..Default::default()
                    },
                    |ctx| show(ctx, &mut open, &snapshot),
                );
            }
            assert!(!open, "close should dismiss the dialog");
        }
    }
    #[test]
    fn unused_relay_does_not_label_a_direct_path_as_relay_and_ipv6_keeps_the_port() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let local = Endpoint {
            address: "[2001:db8::10]:4567".parse().unwrap(),
            protocol: "udp".into(),
            kind: Kind::Interface,
            base: None,
        };
        let remote = Endpoint {
            address: "192.0.2.20:5678".parse().unwrap(),
            protocol: "udp".into(),
            kind: Kind::Interface,
            base: None,
        };
        let relay = Endpoint {
            address: "203.0.113.1:6789".parse().unwrap(),
            protocol: "udp".into(),
            kind: Kind::Relay,
            base: None,
        };
        let snapshot = Snapshot {
            service: "生成连接".into(),
            peer_state: "connected".into(),
            ice_state: "connected".into(),
            local: vec![local.clone(), relay],
            remote: vec![remote.clone()],
            selected: Some(uu_core::connection_info::SelectedPath { local, remote }),
            ..Default::default()
        };
        let mut open = true;
        let mut rendered = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280., 800.),
                    )),
                    ..Default::default()
                },
                |ctx| show(ctx, &mut open, &snapshot),
            );
            rendered = texts(&out.shapes);
        }
        assert!(rendered.iter().any(|s| s == "连接详情"));
        assert!(rendered.iter().any(|s| s == "媒体路径：直连"));
        assert!(!rendered.iter().any(|s| s == "媒体路径：中继"));
        assert!(rendered.iter().any(|s| s == "[2001:db8::10]:4567"));
        assert!(rendered.iter().any(|s| s.contains("未发现 STUN")));
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: Some(egui::Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| show(ctx, &mut open, &snapshot));
        assert!(!open);
    }
}

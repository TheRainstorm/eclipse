//! Group by authenticated client. Screen rows stay visible independently of advanced controls.
mod controls;
use super::Action;
use crate::theme::{self, Tone};
use eframe::egui::{self, RichText};
use std::collections::{BTreeMap, HashMap};
use uu_core::{
    host_admin::{Request, SessionCenter, SessionControl},
    host_input::Collaboration,
    screen_control::RemoteScreen,
};
use uu_plugin_sdk::ui::{icon, icon_button, icon_button_selected, Icon};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum DeviceKey<'a> {
    Peer(&'a str),
    Session(&'a str),
}

impl<'a> DeviceKey<'a> {
    fn new(id: &'a str, peer: &'a str) -> Self {
        // The local service obtains peer from the authenticated session lease.
        // Without that identity even identical device names must stay separate.
        if peer.is_empty() {
            Self::Session(id)
        } else {
            Self::Peer(peer)
        }
    }

    fn id(self) -> &'a str {
        match self {
            Self::Peer(id) | Self::Session(id) => id,
        }
    }
}

pub(crate) fn device_count<'a>(sessions: impl Iterator<Item = (&'a str, &'a str)>) -> usize {
    sessions
        .map(|(id, peer)| DeviceKey::new(id, peer))
        .collect::<std::collections::HashSet<_>>()
        .len()
}

impl From<&SessionCenter> for super::Summary {
    fn from(center: &SessionCenter) -> Self {
        Self {
            devices: device_count(
                center
                    .sessions
                    .iter()
                    .map(|s| (s.id.as_str(), s.peer.as_str())),
            ),
            paused: center.input.keyboard_mouse_paused && !collaborating(center),
        }
    }
}

fn collaborating(center: &SessionCenter) -> bool {
    !center.input.manually_paused && center.sessions.iter().any(|session| {
        session.control.as_ref().is_some_and(|c| c.collaboration == Some(Collaboration::On))
    })
}

struct Device<'a> {
    key: DeviceKey<'a>,
    sessions: Vec<&'a SessionControl>,
}

fn selected_screen(session: &SessionControl) -> Option<&RemoteScreen> {
    let control = session.control.as_ref()?;
    let id = control.display?;
    control.displays.iter().find(|screen| screen.id == id)
}

fn devices(center: &SessionCenter) -> Vec<Device<'_>> {
    let mut peers = BTreeMap::<_, Vec<_>>::new();
    for session in &center.sessions {
        peers
            .entry(DeviceKey::new(&session.id, &session.peer))
            .or_default()
            .push(session);
    }
    let mut groups: Vec<_> = peers
        .into_iter()
        .map(|(key, mut sessions)| {
            sessions.sort_by(|a, b| {
                let order =
                    |s: &SessionControl| selected_screen(s).map_or(i32::MAX, |screen| screen.id);
                order(a).cmp(&order(b)).then_with(|| a.id.cmp(&b.id))
            });
            Device { key, sessions }
        })
        .collect();
    groups.sort_by(|a, b| {
        a.sessions[0]
            .name
            .cmp(&b.sessions[0].name)
            .then(a.key.cmp(&b.key))
    });
    groups
}

fn send_session<'a>(device: &Device<'a>) -> Option<&'a SessionControl> {
    device.sessions.iter().copied().find(|session| {
        session
            .control
            .as_ref()
            .is_some_and(|control| control.file_transfer_available)
    })
}

fn screen_key(session: &SessionControl) -> Option<(&str, Option<i32>)> {
    let screen = selected_screen(session)?;
    // A source name survives enumeration changes between sessions.
    Some((
        &screen.display_name,
        screen.display_name.is_empty().then_some(screen.id),
    ))
}

fn screen_summary(screens: usize, streams: usize) -> String {
    match screens {
        0 => uu_i18n::format!("{} 路连接", streams),
        n if n == streams => uu_i18n::format!("{} 块屏幕", screens),
        _ => uu_i18n::format!("{} 块屏幕 · {} 路连接", screens, streams),
    }
}

fn screen_name(screen: &RemoteScreen) -> String {
    if let Some(number) = uu_core::screen_control::windows_display_number(&screen.display_name) {
        uu_i18n::format!("显示器 {}", number)
    } else if screen.display_name.is_empty() {
        uu_i18n::format!("显示器 {}", screen.id.saturating_add(1))
    } else {
        screen.display_name.clone()
    }
}

// A whole row is one focusable disclosure. Truncate the painted title and keep
// the full name on hover and in the accessibility node at compact widths.
fn disclosure(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    device: bool,
    badge: Option<(&str, Tone)>,
    open: Option<bool>,
) -> egui::Response {
    let h = if device { 52. } else { 44. };
    let (r, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
    let p = crate::theme::palette(ui.visuals());
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(r, 5., p.hover);
    }
    if response.has_focus() {
        ui.painter()
            .rect_stroke(r, 5., egui::Stroke::new(1., p.accent));
    }
    let face_size = if device { 32. } else { 24. };
    let face = egui::Rect::from_center_size(
        egui::pos2(r.left() + 5. + face_size / 2., r.center().y),
        egui::Vec2::splat(face_size),
    );
    if device {
        ui.painter().rect_filled(face, 10., p.tint);
    }
    icon(
        ui.painter(),
        face,
        if device { Icon::Desktop } else { Icon::Picture },
        if device { p.accent } else { p.muted },
    );
    let left = face.right() + 8.;
    let text_width = (r.right() - left - if open.is_some() { 22. } else { 3. }).max(1.);
    let badge = badge.map(|(label, tone)| {
        let (ink, fill) = p.status(tone);
        let text = ui.painter().layout_no_wrap(
            label.into(),
            egui::FontId::proportional(theme::FONT_META),
            ink,
        );
        let size = text.size() + egui::vec2(14., 5.);
        (label, text, size, ink, fill)
    });
    // Preserve a readable title even when a status translation is unusually wide.
    let combined;
    let (badge, subtitle) = match badge {
        Some((state, _, size, ..)) if size.x + 76. > text_width => {
            combined = format!("{state} · {subtitle}");
            (None, combined.as_str())
        }
        _ => (badge, subtitle),
    };
    let badge_width = badge.as_ref().map_or(0., |(_, _, size, ..)| size.x + 8.);
    let first = RichText::new(title).font(theme::bold_font(ui, if device { 16. } else { 14. }));
    let primary = egui::WidgetText::from(first).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        (text_width - badge_width).max(1.),
        egui::TextStyle::Body,
    );
    let secondary = egui::WidgetText::from(subtitle).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        text_width,
        egui::TextStyle::Small,
    );
    let top = r.center().y - (primary.size().y + secondary.size().y + 1.) / 2.;
    ui.painter()
        .galley_with_override_text_color(egui::pos2(left, top), primary.clone(), p.text);
    ui.painter().galley_with_override_text_color(
        egui::pos2(left, top + primary.size().y + 1.),
        secondary,
        p.muted,
    );
    if let Some((_, text, size, ink, fill)) = &badge {
        let rect = egui::Rect::from_min_size(
            egui::pos2(
                left + primary.size().x + 8.,
                top + (primary.size().y - size.y) / 2.,
            ),
            *size,
        );
        ui.painter().rect_filled(rect, rect.height() / 2., *fill);
        ui.painter()
            .galley(rect.center() - text.size() * 0.5, text.clone(), *ink);
    }
    if let Some(open) = open {
        let chevron = egui::pos2(r.right() - 11., r.center().y);
        let points = if open {
            [(-4., -2.), (0., 2.), (4., -2.)]
        } else {
            [(-2., -4.), (2., 0.), (-2., 4.)]
        };
        ui.painter().add(egui::Shape::line(
            points
                .into_iter()
                .map(|(x, y)| chevron + egui::vec2(x, y))
                .collect(),
            egui::Stroke::new(1.5, p.muted),
        ));
    }
    let mut label = format!("{title} · {subtitle}");
    if let Some((state, ..)) = badge {
        label.push_str(" · ");
        label.push_str(state);
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            if open.is_some() {
                egui::WidgetType::CollapsingHeader
            } else {
                egui::WidgetType::Label
            },
            ui.is_enabled(),
            open.unwrap_or(false),
            &label,
        )
    });
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label)
}

fn card(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    let frame = crate::theme::card(ui.visuals()).inner_margin(7.);
    let width = (ui.available_width()
        - frame.inner_margin.sum().x
        - frame.outer_margin.sum().x
        - 2. * frame.stroke.width)
        .max(1.);
    frame.show(ui, |ui| {
        ui.set_width(width);
        contents(ui);
    });
}

pub(crate) fn show(ui: &mut egui::Ui, center: &SessionCenter) -> Vec<Action> {
    render(ui, center, true, true, true)
}

pub(crate) fn render(
    ui: &mut egui::Ui,
    center: &SessionCenter,
    local: bool,
    manage: bool,
    can_send: bool,
) -> Vec<Action> {
    let mut actions = Vec::new();
    let groups = devices(center);
    let settings = ui.make_persistent_id("host-global-session-settings");
    let mut edit = ui.data(|d| d.get_temp::<bool>(settings)).unwrap_or(false);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.;
        let mut policy = center.input.policy;
        let game = ui
            .add_enabled_ui(manage, |ui| {
                theme::compact_switch(ui, &mut policy.game_room, uu_i18n::text("共享游戏厅"))
            })
            .inner
            .on_hover_text(uu_i18n::text(
                "新加入的会话仅观看；由你逐项开启键盘、鼠标和手柄。",
            ));
        if game.changed() {
            actions.push(Action::Request(Request::SetHostInput { policy }));
        }
        if ui
            .add_enabled(
                manage && !groups.is_empty(),
                theme::secondary_button(uu_i18n::text("全部仅观看")).small(),
            )
            .clicked()
        {
            actions.push(Action::Request(Request::AllViewOnly));
        }
        if local {
            let paused = center.input.manually_paused;
            let label = uu_i18n::text(if paused {
                "恢复键鼠"
            } else {
                "暂停远程键鼠"
            });
            if icon_button_selected(ui, Icon::Keyboard, label, paused).clicked() {
                actions.push(Action::Request(Request::PauseHostInput { paused: !paused }));
            }
            if icon_button_selected(ui, Icon::Settings, uu_i18n::text("会话中心设置"), edit)
                .clicked()
            {
                edit = !edit;
                ui.data_mut(|d| d.insert_temp(settings, edit));
            }
        }
    });
    if center.input.keyboard_mouse_paused {
        theme::pill(
            ui,
            if collaborating(center) {
                uu_i18n::text("本机优先已暂停普通会话，同屏协作仍可操作")
            } else {
                uu_i18n::text("远程键鼠已暂停，手柄不受影响")
            },
            Tone::Warning,
        );
    }
    if let Some(error) = center.desktop.as_ref().and_then(|d| d.error.as_ref()) {
        ui.colored_label(crate::theme::palette(ui.visuals()).warning, error);
    }
    if local && edit {
        card(ui, |ui| host_settings(ui, center, &mut actions));
    }
    if groups.is_empty() {
        ui.add_space(8.);
        ui.weak(uu_i18n::text(
            "当前没有连接的会话。设备连接后，可在这里查看和管理会话。",
        ));
    }
    for (index, group) in groups.iter().enumerate() {
        let name = &group.sessions[0].name;
        let mut streams = HashMap::new();
        for session in &group.sessions {
            *streams.entry(screen_key(session)).or_insert(0) += 1;
        }
        let screens = streams.keys().flatten().count();
        let mut summary = screen_summary(screens, group.sessions.len());
        if index > 0 && groups[index - 1].sessions[0].name == *name
            || groups
                .get(index + 1)
                .is_some_and(|g| g.sessions[0].name == *name)
        {
            summary.push_str(" · ");
            summary.extend(group.key.id().chars().take(10));
        }
        ui.add_space(3.);
        ui.push_id(("host-session-device", group.key), |ui| {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = controls::GAP;
                    let width = (ui.available_width() - controls::WIDTH).max(1.);
                    let header = ui
                        .allocate_ui_with_layout(
                            egui::vec2(width, 52.),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_width(width);
                                disclosure(ui, name, &summary, true, None, None)
                            },
                        )
                        .inner;
                    if manage && ui.is_enabled() {
                        header.context_menu(|ui| {
                            controls::context_menu(ui, group, can_send, &mut actions)
                        });
                    }
                    ui.add_enabled_ui(manage, |ui| controls::permissions(ui, group, &mut actions));
                });
                for session in &group.sessions {
                    ui.separator();
                    ui.push_id(("host-session", &session.id), |ui| {
                        screen_row(
                            ui,
                            session,
                            streams[&screen_key(session)] > 1,
                            center,
                            local,
                            manage,
                            &mut actions,
                        )
                    });
                }
            })
        });
    }
    actions
}

fn host_settings(ui: &mut egui::Ui, center: &SessionCenter, actions: &mut Vec<Action>) {
    let mut policy = center.input.policy;
    theme::setting_switch(
        ui,
        &mut policy.local_priority,
        uu_i18n::text("本机键鼠优先"),
    );
    ui.add_enabled_ui(policy.local_priority, |ui| {
        theme::setting_switch(
            ui,
            &mut policy.automatic_resume,
            uu_i18n::text("空闲 3 秒后恢复"),
        )
        .on_hover_text(uu_i18n::text("本机空闲 3 秒后自动恢复远程键鼠"));
    });
    if policy.local_priority && !center.input.local_activity_supported {
        ui.colored_label(
            crate::theme::palette(ui.visuals()).warning,
            uu_i18n::text(if cfg!(windows) {
                "本机输入优先暂不可用"
            } else {
                "当前平台尚不支持本机输入优先"
            }),
        )
        .on_hover_text(uu_i18n::text(
            "检测不可用时不会自动让本机键鼠优先；仍可手动暂停远程键鼠。",
        ));
    }
    if policy != center.input.policy {
        actions.push(Action::Request(Request::SetHostInput { policy }));
    }
    if let Some(desktop) = &center.desktop {
        ui.separator();
        ui.label(RichText::new(uu_i18n::text("最后一个串流会话结束后")).strong())
            .on_hover_text(uu_i18n::text(
                "多个屏幕和客户端共用此策略；异常断线保留 10 秒重连时间。",
            ));
        let mut policy = desktop.policy;
        ui.horizontal_wrapped(|ui| {
            crate::theme::Select::from_id_salt("host-lock-policy")
                .selected_text(policy.label())
                .show_ui(ui, |ui| {
                    for value in uu_core::host_lock::Policy::ALL {
                        crate::theme::selectable_value(ui, &mut policy, value, value.label());
                    }
                });
            if ui
                .add(crate::theme::secondary_button(uu_i18n::text("锁定本机")).small())
                .clicked()
            {
                actions.push(Action::Request(Request::LockDesktop));
            }
        });
        if policy != desktop.policy {
            actions.push(Action::Request(Request::SetLockPolicy { policy }));
        }
    }
}

fn screen_row(
    ui: &mut egui::Ui,
    session: &SessionControl,
    same_screen: bool,
    center: &SessionCenter,
    local: bool,
    manage: bool,
    actions: &mut Vec<Action>,
) {
    let screen = selected_screen(session);
    let title = screen
        .map(screen_name)
        .unwrap_or_else(|| uu_i18n::text("当前显示器").into());
    let mut status = session.status.clone();
    if same_screen {
        status.push_str(" · ");
        status.extend(session.id.chars().take(8));
    }
    let badge = session.control.as_ref().and_then(|control| {
        if control.keyboard_mouse_active && !center.input.manually_paused
            && (!center.input.keyboard_mouse_paused || control.collaboration == Some(Collaboration::On)) {
            Some((uu_i18n::text("键鼠控制中"), Tone::Success))
        } else if control.input == uu_core::device_trust::InputPermissions::NONE {
            Some((uu_i18n::text("仅观看"), Tone::Neutral))
        } else {
            None
        }
    });
    let id = ui.make_persistent_id("edit");
    let mut open = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    if disclosure(ui, &title, &status, false, badge, local.then_some(open)).clicked() && local {
        open = !open;
        ui.data_mut(|d| d.insert_temp(id, open));
    }
    if let Some(control) = &session.control {
        if let Some(mode) = control.collaboration {
            let mut enabled = mode != Collaboration::Off;
            ui.horizontal_wrapped(|ui| {
                let response = ui.add_enabled_ui(manage, |ui| {
                    theme::compact_switch(ui, &mut enabled, uu_i18n::text("同屏协作"))
                }).inner.on_hover_text(uu_i18n::text(
                    "双方各用一支鼠标，键盘输入当前活动窗口。此路暂不受本机优先影响，手动暂停仍有效。仅适用于普通桌面。"
                ));
                if response.changed() {
                    actions.push(Action::Request(Request::Collaboration {
                        session: session.id.clone(), enabled,
                    }));
                }
                ui.weak(uu_i18n::text("独立鼠标 · 共享焦点"));
            });
            if mode == Collaboration::Failed {
                ui.colored_label(theme::palette(ui.visuals()).warning,
                    uu_i18n::text("独立鼠标不可用，已暂停此路键鼠。关闭同屏协作可恢复普通控制。"));
            }
        }
        for error in [
            control.gamepad_error.as_ref(),
            control.quality_error.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            ui.colored_label(crate::theme::palette(ui.visuals()).warning, error);
        }
    }
    if !local || !open {
        return;
    }
    ui.horizontal(|ui| {
        ui.label(RichText::new(uu_i18n::text("输入权限")).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if icon_button(ui, Icon::Exit, uu_i18n::text("断开此会话")).clicked() {
                actions.push(Action::Request(Request::Disconnect {
                    session: session.id.clone(),
                }));
            }
        });
    });
    let Some(control) = &session.control else {
        ui.weak(uu_i18n::text("此会话尚未建立控制通道。"));
        return;
    };
    let mut input = control.input;
    ui.horizontal_wrapped(|ui| {
        if crate::sharing_ui::input_permissions(ui, &mut input, control.max_input) {
            actions.push(Action::Request(Request::SessionPermissions {
                session: session.id.clone(),
                input,
            }));
        }
        if control.gamepads > 0 {
            ui.weak(format!("×{}", control.gamepads))
                .on_hover_text(uu_i18n::format!("手柄 {} 个", control.gamepads));
        }
    });
    if !control.keyboard_mouse_active
        && (input.keyboard || input.mouse)
        && !center.input.keyboard_mouse_paused
    {
        ui.weak(uu_i18n::text("键鼠控制权由当前取得控制的一方使用。"));
    }
    if !control.displays.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label(uu_i18n::text("显示器"));
            let mut selected = control.display;
            crate::theme::Select::from_id_salt("display")
                .selected_text(title)
                .show_ui(ui, |ui| {
                    for screen in &control.displays {
                        crate::theme::selectable_value(
                            ui,
                            &mut selected,
                            Some(screen.id),
                            screen_name(screen),
                        );
                    }
                });
            if let Some(id) = selected.filter(|id| Some(*id) != control.display) {
                actions.push(Action::Request(Request::SessionDisplay {
                    session: session.id.clone(),
                    id,
                }));
            }
        });
    }
    if control.fps > 0 && control.bitrate_kbps > 0 {
        quality(ui, session, (control.fps, control.bitrate_kbps), actions);
    }
}

fn quality(
    ui: &mut egui::Ui,
    session: &SessionControl,
    current: (u32, u32),
    actions: &mut Vec<Action>,
) {
    let draft = ui.make_persistent_id("quality");
    let (previous, mut value) = ui
        .data(|data| data.get_temp::<((u32, u32), (u32, u32))>(draft))
        .unwrap_or((current, current));
    if previous == value {
        value = current;
    }
    let (mut fps, mut bitrate) = value;
    ui.horizontal_wrapped(|ui| {
        ui.label(uu_i18n::text("帧率"));
        crate::theme::number_input(
            ui,
            egui::DragValue::new(&mut fps).range(5..=240).suffix(" FPS"),
        );
        ui.label(uu_i18n::text("码率"));
        crate::theme::number_input(
            ui,
            egui::DragValue::new(&mut bitrate)
                .range(64..=1_000_000)
                .suffix(" kbps"),
        );
        let changed = (fps, bitrate) != current;
        if ui
            .add_enabled(
                changed,
                crate::theme::secondary_button(uu_i18n::text("应用")).small(),
            )
            .on_hover_text(uu_i18n::text("应用画质设置"))
            .clicked()
        {
            actions.push(Action::Request(Request::SessionQuality {
                session: session.id.clone(),
                update: uu_core::native_quality::Update {
                    fps,
                    bitrate_kbps: Some(bitrate),
                    rate_control: None,
                },
            }));
        }
    });
    ui.data_mut(|d| d.insert_temp(draft, (current, (fps, bitrate))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_peer_groups_screens_without_merging_names_or_unknown_identities() {
        let mut center = super::super::fixture();
        for session in &mut center.sessions {
            session.name = "Same display name".into();
        }
        let mut duplicate = center.sessions[0].clone();
        duplicate.id = "another-window".into();
        center.sessions.push(duplicate);
        for id in ["pending1", "pending2"] {
            let mut missing = center.sessions[0].clone();
            missing.id = id.into();
            missing.peer.clear();
            missing.control = None;
            center.sessions.push(missing);
        }
        let snapshot = |center: &SessionCenter| {
            devices(center)
                .iter()
                .map(|g| {
                    (
                        g.key.id().to_owned(),
                        g.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
                        screen_summary(
                            g.sessions
                                .iter()
                                .filter_map(|s| screen_key(s))
                                .collect::<std::collections::HashSet<_>>()
                                .len(),
                            g.sessions.len(),
                        ),
                    )
                })
                .collect::<Vec<_>>()
        };
        let groups = snapshot(&center);
        assert_eq!(groups.len(), 4);
        assert_eq!(super::super::Summary::from(&center).devices, groups.len());
        assert_eq!(groups[0].1, ["another-window", "demo-a1", "demo-a2"]);
        assert_eq!(groups[0].2, uu_i18n::format!("{} 块屏幕 · {} 路连接", 2, 3));
        assert_eq!(groups[2].2, uu_i18n::format!("{} 路连接", 1));
        center.sessions.reverse();
        assert_eq!(snapshot(&center), groups);
    }

    #[test]
    fn compact_panel_expands_and_disconnects_only_the_clicked_screen() {
        let center = super::super::fixture();
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let width = 320.;
        let frame = |pos: Option<egui::Pos2>| {
            let events = pos
                .map(|pos| {
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: Default::default(),
                        },
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: Default::default(),
                        },
                    ]
                })
                .unwrap_or_default();
            let mut actions = vec![];
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 800.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        actions = show(ui, &center);
                    });
                },
            );
            let text = output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        egui::Rect::from_min_size(t.pos, t.galley.size()),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (text, actions)
        };
        let rect_of = |rows: &[(String, egui::Rect)], label: &str| {
            rows.iter()
                .find_map(|(s, r)| (s == label).then_some(*r))
                .unwrap()
        };
        let _ = frame(None);
        let (rows, _) = frame(None);
        let name = uu_i18n::format!("显示器 {}", 2);
        for (label, target) in [
            ("键盘", uu_core::host_admin::InputDevice::Keyboard),
            ("鼠标", uu_core::host_admin::InputDevice::Mouse),
            ("手柄", uu_core::host_admin::InputDevice::Gamepad),
        ] {
            let key = egui::Id::new(("client-input", "controller-b", uu_i18n::text(label)));
            let pos = ctx
                .data(|data| data.get_temp::<egui::Rect>(key))
                .unwrap()
                .center();
            let (_, actions) = frame(Some(pos));
            assert!(
                matches!(actions.as_slice(),
                [Action::Request(Request::ClientInput { session, device, enabled: true })]
                if session == "demo-b1" && *device == target),
                "{actions:?}"
            );
        }
        assert!(!rows.iter().any(|(s, _)| s == uu_i18n::text("输入权限")));
        assert!(rows.iter().any(|(s, _)| s == uu_i18n::text("共享游戏厅")));
        assert!(rows.iter().any(|(s, _)| s == uu_i18n::text("全部仅观看")));
        assert!(rows.iter().any(|(s, _)| s == "Travel"));
        let pointer = rect_of(&rows, uu_i18n::text("同屏协作"));
        let (_, actions) = frame(Some(pointer.center() - egui::vec2(pointer.width() / 2. + 20., 0.)));
        assert!(matches!(actions.as_slice(),
            [Action::Request(Request::Collaboration { session, enabled:false })] if session == "demo-a1"
        ), "{actions:?}");
        let _ = frame(Some(rect_of(&rows, &name).center()));
        let (rows, _) = frame(None);
        let controls = rect_of(&rows, uu_i18n::text("输入权限"));
        assert!(
            rows.iter().all(|(_, r)| r.right() <= width + 1.),
            "expanded text must fit the compact viewport: {rows:?}"
        );
        let (_, actions) = frame(Some(rect_of(&rows, uu_i18n::text("键盘")).center()));
        assert!(
            matches!(actions.as_slice(),[Action::Request(Request::SessionPermissions{session,input})] if session=="demo-a2" && input.keyboard && !input.mouse)
        );
        let (_, actions) = frame(Some(egui::pos2(width - 31., controls.center().y)));
        assert!(
            matches!(actions.as_slice(),[Action::Request(Request::Disconnect{session})] if session=="demo-a2"),
            "{actions:?}"
        );
    }

    #[test]
    fn one_device_level_send_menu_targets_an_available_session() {
        let mut center = super::super::fixture();
        center
            .sessions
            .retain(|session| session.peer == "controller-a");
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let frame = |pos: Option<egui::Pos2>, button: egui::PointerButton| {
            let events = pos
                .map(|pos| {
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button,
                            pressed: true,
                            modifiers: Default::default(),
                        },
                        egui::Event::PointerButton {
                            pos,
                            button,
                            pressed: false,
                            modifiers: Default::default(),
                        },
                    ]
                })
                .unwrap_or_default();
            let mut actions = vec![];
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(320., 800.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        actions = show(ui, &center);
                    });
                },
            );
            let text = output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        egui::Rect::from_min_size(t.pos, t.galley.size()),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (text, actions)
        };
        let rect_of = |rows: &[(String, egui::Rect)], label: &str| {
            rows.iter()
                .find_map(|(s, r)| (s == label).then_some(*r))
                .unwrap()
        };
        let _ = frame(None, egui::PointerButton::Primary);
        let (rows, actions) = frame(None, egui::PointerButton::Primary);
        assert!(actions.is_empty());
        assert_eq!(
            rows.iter()
                .filter(|(text, _)| text == uu_i18n::text("发送…"))
                .count(),
            0,
            "send belongs only in the client context menu: {rows:?}"
        );
        assert!(!rows
            .iter()
            .any(|(text, _)| text == uu_i18n::text("发送文件…")));
        assert!(!rows
            .iter()
            .any(|(text, _)| text == uu_i18n::text("发送文件夹…")));

        let _ = frame(
            Some(rect_of(&rows, "Studio").center()),
            egui::PointerButton::Secondary,
        );
        let (rows, _) = frame(None, egui::PointerButton::Primary);
        assert!(rows
            .iter()
            .any(|(text, _)| text == uu_i18n::text("发送文件…")));
        assert!(rows
            .iter()
            .any(|(text, _)| text == uu_i18n::text("发送文件夹…")));
        let (_, actions) = frame(
            Some(rect_of(&rows, uu_i18n::text("发送文件…")).center()),
            egui::PointerButton::Primary,
        );
        assert!(
            matches!(actions.as_slice(), [Action::ChooseFiles { session }] if session == "demo-a1"),
            "{actions:?}"
        );
    }

    #[test]
    fn send_entry_is_hidden_without_a_session_transfer_channel() {
        let mut center = super::super::fixture();
        for session in &mut center.sessions {
            session.control.as_mut().unwrap().file_transfer_available = false;
        }
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320., 800.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = show(ui, &center);
                });
            },
        );
        assert!(!output.shapes.into_iter().any(|shape| matches!(
            shape.shape,
            egui::Shape::Text(text) if text.galley.text() == uu_i18n::text("发送…")
        )));
    }
}

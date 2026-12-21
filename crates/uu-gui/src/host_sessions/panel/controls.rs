//! Device actions always address one live session, never a display name.
use super::{send_session, Action, Device};
use crate::theme;
use eframe::egui::{self, pos2, vec2, Color32, Painter, Rect, Stroke};
use uu_core::host_admin::{InputDevice, Request};
use uu_i18n::text;
use uu_plugin_sdk::ui::{icon, Icon};

const SIZE: f32 = 30.;
pub(super) const GAP: f32 = 4.;
pub(super) const WIDTH: f32 = 4. * (SIZE + GAP);

fn symbol(p: &Painter, rect: Rect, button: InputDevice, ink: Color32) {
    let c = rect.center();
    let at = |x: f32, y: f32| c + vec2(x, y);
    let stroke = Stroke::new(1.55, ink);
    match button {
        InputDevice::Keyboard => icon(p, rect, Icon::Keyboard, ink),
        InputDevice::Mouse => {
            p.rect_stroke(Rect::from_center_size(c, vec2(12., 18.)), 6., stroke);
            p.line_segment([at(0., -5.), at(0., -2.)], Stroke::new(2., ink));
        }
        InputDevice::Gamepad => {
            p.add(egui::Shape::closed_line(
                vec![
                    at(-5., -5.5),
                    at(5., -5.5),
                    at(7.5, -4.),
                    at(9.5, 3.5),
                    at(9., 5.5),
                    at(7., 6.),
                    at(4., 3.),
                    at(-4., 3.),
                    at(-7., 6.),
                    at(-9., 5.5),
                    at(-9.5, 3.5),
                    at(-7.5, -4.),
                ],
                stroke,
            ));
            p.line_segment([at(-6., -1.), at(-2., -1.)], stroke);
            p.line_segment([at(-4., -3.), at(-4., 1.)], stroke);
            p.circle_filled(at(3., 0.), 1.1, ink);
            p.circle_filled(at(5.5, -2.), 1.1, ink);
        }
    }
}

pub(super) fn permissions(ui: &mut egui::Ui, device: &Device<'_>, actions: &mut Vec<Action>) {
    for (button, label) in [
        (InputDevice::Keyboard, text("键盘")),
        (InputDevice::Mouse, text("鼠标")),
        (InputDevice::Gamepad, text("手柄")),
    ] {
        let mut total = 0;
        let mut granted = 0;
        for control in device.sessions.iter().filter_map(|s| s.control.as_ref()) {
            if button.enabled(control.max_input) {
                total += 1;
                granted += usize::from(button.enabled(control.input));
            }
        }
        let all = total > 0 && granted == total;
        let mixed = granted > 0 && !all;
        let enabled = ui.is_enabled() && total > 0;
        let sense = if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(SIZE), sense);
        let p = theme::palette(ui.visuals());
        let highlight = enabled && (response.hovered() || response.has_focus());
        let (bg, ink) = if all {
            (
                if highlight {
                    p.primary_hover
                } else {
                    p.primary
                },
                p.primary_text,
            )
        } else if mixed || highlight {
            (p.tint, p.accent)
        } else {
            (p.base, p.muted)
        };
        ui.painter().rect_filled(rect, 8., bg);
        if !all || response.has_focus() {
            ui.painter().rect_stroke(
                rect.shrink(0.5),
                8.,
                Stroke::new(1., if highlight { p.accent } else { p.border }),
            );
        }
        symbol(ui.painter(), rect, button, ink);
        if mixed {
            let mark = pos2(rect.center().x, rect.bottom() - 2.);
            ui.painter().line_segment(
                [mark - vec2(4., 0.), mark + vec2(4., 0.)],
                Stroke::new(2., ink),
            );
        }
        let state = text(if total == 0 {
            "未授权"
        } else if mixed {
            "部分开启"
        } else if all {
            "已开启"
        } else {
            "已关闭"
        });
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, all, label)
        });
        #[cfg(test)]
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                egui::Id::new(("client-input", device.key.id(), label)),
                rect,
            )
        });
        if response
            .on_hover_text(format!("{label} · {state}"))
            .clicked()
            && enabled
        {
            actions.push(Action::Request(Request::ClientInput {
                session: device.sessions[0].id.clone(),
                device: button,
                enabled: !all,
            }));
        }
    }
    let p = *theme::palette(ui.visuals());
    let label = text("强制断开客户端");
    let (rect, disconnect) = ui.allocate_exact_size(egui::Vec2::splat(SIZE), egui::Sense::click());
    uu_plugin_sdk::ui::ghost_background(ui, &disconnect, false);
    icon(ui.painter(), rect, Icon::Exit, p.danger);
    disconnect.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    if disconnect.on_hover_text(label).clicked() {
        actions.push(Action::Request(Request::DisconnectClient {
            session: device.sessions[0].id.clone(),
        }));
    }
}

pub(super) fn context_menu(
    ui: &mut egui::Ui,
    device: &Device<'_>,
    can_send: bool,
    actions: &mut Vec<Action>,
) {
    theme::compact_menu_style(ui);
    ui.set_width(186.);
    if let Some(target) = send_session(device).filter(|_| can_send) {
        for (label, icon, folder) in [
            ("发送文件…", Icon::File, false),
            ("发送文件夹…", Icon::Folder, true),
        ] {
            if theme::menu_control(ui, text(label), Some(icon), false, false, "", false).clicked() {
                let session = target.id.clone();
                actions.push(if folder {
                    Action::ChooseFolder { session }
                } else {
                    Action::ChooseFiles { session }
                });
                ui.close_menu();
            }
        }
        ui.separator();
    }
    if theme::menu_control(
        ui,
        text("强制断开客户端"),
        Some(Icon::Exit),
        false,
        false,
        "",
        false,
    )
    .clicked()
    {
        actions.push(Action::Request(Request::DisconnectClient {
            session: device.sessions[0].id.clone(),
        }));
        ui.close_menu();
    }
}

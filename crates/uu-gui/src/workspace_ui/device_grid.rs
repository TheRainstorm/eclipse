//! Saved-device shortcuts, independent of the detail editor and its route picker.
use super::{device_initial, device_placeholder_color, theme, Action, Info, LaunchConfig, Profile, Workspace};
use crate::{
    device_presence::Status,
    ui::{icon, Icon},
};
use eframe::egui::{self, pos2, vec2, Color32, Rect, Response, RichText, Sense, Stroke, Ui, Vec2};

const GUTTER: f32 = 22.;

impl Workspace {
    pub(super) fn device_grid(
        &mut self,
        ui: &mut Ui,
        info: &Info,
        profiles: &[Profile],
        actions: &mut Vec<Action>,
    ) {
        self.device_management_toolbar(ui, profiles);
        if profiles.is_empty() {
            self.empty_library(ui, info, actions);
            return;
        }
        let width = self.device_icon_size.min(ui.available_width()).max(1.);
        let columns = ((ui.available_width() + GUTTER) / (width + GUTTER))
            .floor()
            .clamp(1., 32.) as usize;
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(GUTTER);
            for row in profiles.chunks(columns) {
                ui.horizontal_top(|ui| {
                    for profile in row {
                        let response = ui
                            .push_id(&profile.id, |ui| self.device_tile(ui, width, profile, actions))
                            .inner;
                        self.device_management_drag(ui, &response, &profile.id);
                    }
                });
            }
        });
        if self.management.active {
            ui.add_space(70.);
        }
        self.finish_device_management();
    }

    fn empty_library(&mut self, ui: &mut Ui, info: &Info, actions: &mut Vec<Action>) {
        let p = theme::palette(ui.visuals());
        let top = ((ui.clip_rect().height() - 330.) * 0.36).clamp(0., 145.);
        ui.add_space(top);
        ui.vertical_centered(|ui| {
            let width = ui.available_width().min(450.);
            let frame = if self.dark_background {
                theme::card(ui.visuals())
            } else {
                egui::Frame::none()
            };
            frame.show(ui, |ui| {
                ui.set_width((width - frame.total_margin().sum().x).max(1.));
                ui.vertical_centered(|ui| {
                    ui.add_space(10.);
                    let (rect, _) = ui.allocate_exact_size(vec2(180., 104.), Sense::hover());
                    let center = rect.center();
                    ui.painter().circle_filled(center, 50., p.tint);
                    for (offset, radius) in [(vec2(-62., 16.), 6.), (vec2(48., -32.), 4.), (vec2(66., 8.), 3.)] {
                        ui.painter()
                            .circle_filled(center + offset, radius, p.primary.gamma_multiply(0.35));
                    }
                    monitor(ui.painter(), rect, "＋", p.accent, p.card);
                    ui.add_space(5.);
                    ui.label(RichText::new(uu_i18n::text("尚未添加设备")).font(theme::bold_font(ui, 22.)));
                    ui.label(RichText::new(uu_i18n::text("添加远端电脑，或先进行本机串流测试。")).color(p.muted));
                    ui.add_space(10.);
                    if ui
                        .add(theme::primary_button(uu_i18n::text("添加第一台电脑")).min_size(vec2(170., 36.)))
                        .clicked()
                    {
                        self.new_device(None, None);
                    }
                    if !info.nearby.is_empty() {
                        ui.menu_button(uu_i18n::text("选择附近电脑"), |ui| {
                            for (name, address) in &info.nearby {
                                if theme::menu_action(ui, true, name).on_hover_text(address).clicked() {
                                    self.new_device(None, None);
                                    if let Some(editor) = &mut self.editor {
                                        editor.name = name.clone();
                                        editor.set_address(address.clone());
                                    }
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                    if ui.add(theme::ghost_button(uu_i18n::text("本机串流测试"))).clicked() {
                        actions.push(Action::SelfStream);
                    }
                });
            });
        });
    }

    fn device_tile(&mut self, ui: &mut Ui, width: f32, profile: &Profile, actions: &mut Vec<Action>) -> Response {
        let p = theme::palette(ui.visuals());
        let managing = self.management.active;
        let selected = managing && self.management.selected.contains(&profile.id);
        let status = self.presence.status(&profile.id);
        let state = uu_i18n::text(match status {
            Status::Online => "在线",
            Status::Offline => "离线",
            Status::Unknown => "状态未知",
        });
        let muted = if self.dark_background { Color32::from_gray(218) } else { p.muted };
        let ink = if status == Status::Offline { muted } else if self.dark_background { Color32::WHITE } else { p.text };
        let name = single_line(ui, &profile.name, self.device_text_size, ink, width);
        let caption = single_line(ui, state, theme::FONT_META, muted, width);
        let picture_size = vec2(width, width * 9. / 16.);
        let size = vec2(width, picture_size.y + 10. + name.size().y + caption.size().y);
        let sense = if managing { Sense::click_and_drag() } else { Sense::click() };
        let (rect, response) = ui.allocate_exact_size(size, sense);
        let picture = Rect::from_min_size(rect.min, picture_size);
        let assist = profile.is_assistance();
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                if managing {
                    uu_i18n::format!("选择设备 {}", profile.name)
                } else if assist {
                    format!("{} · {}", uu_i18n::text("远程协助"), profile.name)
                } else {
                    uu_i18n::format!("连接 {}", profile.name)
                },
            )
        });

        let action_id = egui::Id::new(("device-actions", &profile.id));
        let show_actions = !managing && (response.contains_pointer() || response.has_focus()
            || ui.memory(|m| m.has_focus(action_id)));
        let more = show_actions.then(|| {
            let hit = Rect::from_center_size(picture.right_top() + vec2(-18., 18.), Vec2::splat(28.));
            ui.interact(hit, action_id, Sense::click())
        });
        let more_clicked = more.as_ref().is_some_and(Response::clicked);
        let summary = profile.route().map(|route| route.destination.label())
            .unwrap_or_else(|_| uu_i18n::text("请选择可用连接方式"));
        if ui.is_rect_visible(rect) {
            let painter = ui.painter();
            let hover = response.hovered() || more.as_ref().is_some_and(Response::hovered);
            let mut preview = painter.clone();
            // The wallpaper remains visible through the picture; the caption
            // and the focus ring retain their own contrast.
            let opacity = match (status, self.dark_background) {
                (Status::Offline, _) => 0.44,
                (_, true) if !hover && !selected => 0.82,
                _ => 1.,
            };
            preview.multiply_opacity(opacity);
            self.paint_device_picture(&preview, picture, profile);
            if selected || response.has_focus() || hover {
                let stroke = if selected || response.has_focus() {
                    Stroke::new(2., p.primary)
                } else {
                    Stroke::new(1.5, p.accent)
                };
                painter.rect_stroke(picture.expand(2.), 10., stroke);
            }
            let y = picture.bottom() + 7.;
            let caption_y = y + name.size().y + 3.;
            for (line, top, color) in [(name, y, ink), (caption, caption_y, muted)] {
                let origin = pos2(rect.center().x - line.size().x * 0.5, top);
                if self.dark_background {
                    painter.galley_with_override_text_color(
                        origin + vec2(0., 1.), line.clone(), Color32::from_black_alpha(214),
                    );
                }
                painter.galley(origin, line, color);
            }
            if let Some(more) = &more {
                let active = more.hovered() || more.has_focus();
                painter.rect_filled(more.rect, 8., if active { p.tint } else { p.card });
                if more.has_focus() {
                    painter.rect_stroke(more.rect, 8., Stroke::new(1.5, p.accent));
                }
                icon(painter, more.rect, Icon::More, if active { p.accent } else { p.muted });
            } else if selected {
                let center = picture.right_top() + vec2(-14., 14.);
                painter.circle_filled(center, 10., p.primary);
                painter.add(egui::Shape::line(
                    vec![center + vec2(-4., 0.), center + vec2(-1., 3.), center + vec2(5., -4.)],
                    Stroke::new(2., p.primary_text),
                ));
            }
        }
        if response.clicked() && !more_clicked {
            if managing {
                if !self.management.selected.remove(&profile.id) {
                    self.management.selected.insert(profile.id.clone());
                }
            } else {
                actions.push(Action::Open(profile.id.clone(), LaunchConfig::Selected));
            }
        }
        self.device_context_menu(&response, more.as_ref(), profile, actions);
        if let Some(more) = more {
            let label = uu_i18n::text("设备操作");
            more.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label));
            more.on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(label);
        }
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(format!("{}\n{summary} · {state}", profile.name))
    }
}

fn single_line(ui: &Ui, text: &str, size: f32, color: Color32, width: f32) -> std::sync::Arc<egui::Galley> {
    let mut job =
        egui::text::LayoutJob::simple_singleline(text.to_owned(), egui::FontId::proportional(size), color);
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    ui.painter().layout_job(job)
}

pub(super) fn placeholder(painter: &egui::Painter, rect: Rect, profile: &Profile) {
    let p = theme::palette(&painter.ctx().style().visuals);
    let accent = device_placeholder_color(&profile.id);
    let base = p.card.lerp_to_gamma(accent, 0.15);
    painter.rect_filled(rect, 8., base);
    // Two quiet, overlapping ridges. Keep them inside the rounded canvas.
    let mut mesh = egui::Mesh::default();
    let phase = f32::from(accent.r()) / 30.;
    for layer in [0., 1.] {
        let color = base.lerp_to_gamma(accent, 0.13 + 0.13 * layer);
        for i in 0..=48 {
            let u = (1. - (i as f32 / 48. * std::f32::consts::PI).cos()) * 0.5;
            let y = 0.60 + 0.15 * layer + 0.095 * (u * 7. + phase + layer * 3.).sin();
            let x = rect.left() + u * rect.width();
            let distance = (x - rect.left()).min(rect.right() - x);
            let radius = 8.;
            let bottom =
                rect.bottom() - radius + (radius * radius - (radius - distance).max(0.).powi(2)).max(0.).sqrt();
            let start = mesh.vertices.len() as u32;
            let horizon = rect.top() + y * rect.height();
            mesh.colored_vertex(pos2(x, horizon - 0.6), Color32::TRANSPARENT);
            mesh.colored_vertex(pos2(x, horizon + 0.6), color);
            mesh.colored_vertex(pos2(x, bottom), color);
            if i > 0 {
                for n in [start, start + 1] {
                    mesh.add_triangle(n - 3, n - 2, n);
                    mesh.add_triangle(n - 2, n + 1, n);
                }
            }
        }
    }
    painter.add(egui::Shape::mesh(mesh));
    let ink = if painter.ctx().style().visuals.dark_mode {
        p.text
    } else {
        accent
    };
    monitor(painter, rect, &device_initial(&profile.name), ink, p.card);
}

fn monitor(painter: &egui::Painter, rect: Rect, letter: &str, ink: Color32, fill: Color32) {
    let scale = rect.height().min(190.);
    let center = rect.center() - vec2(0., scale * 0.035);
    let screen = Rect::from_center_size(center, vec2(scale * 0.62, scale * 0.40));
    let line = Stroke::new((scale / 60.).clamp(1., 2.5), ink);
    let foot = screen.center_bottom() + vec2(0., scale * 0.085);
    painter.line_segment([screen.center_bottom(), foot], line);
    painter.line_segment([foot - vec2(scale * 0.13, 0.), foot + vec2(scale * 0.13, 0.)], line);
    painter.rect(screen, scale * 0.045, fill, line);
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        letter,
        egui::FontId::proportional(scale * 0.20),
        ink,
    );
}

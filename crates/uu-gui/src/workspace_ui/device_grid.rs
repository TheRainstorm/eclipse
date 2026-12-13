//! Saved-device shortcuts, independent of the detail editor and its route picker.
use super::{device_initial, device_placeholder_color, theme, Action, Info, LaunchConfig, Profile, Workspace};
use crate::{
    device_presence::Status,
    ui::{icon, icon_button, icon_menu, Icon},
};
use eframe::egui::{self, pos2, vec2, Color32, Rect, Response, RichText, Sense, Stroke, Ui, Vec2};

const GUTTER: f32 = 16.;
const INSET: f32 = 8.;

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
        let p = theme::palette(ui.visuals());
        let mut header = egui::Frame::none();
        if self.dark_background {
            header = header
                .fill(p.card.gamma_multiply(0.94))
                .rounding(12.)
                .inner_margin(egui::Margin::symmetric(14., 5.));
        }
        header.show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(40.);
                let title = if self.management.active {
                    "设备管理"
                } else {
                    "我的设备"
                };
                ui.label(
                    RichText::new(uu_i18n::text(title))
                        .font(theme::bold_font(ui, 22.))
                        .color(p.text),
                );
                theme::pill(ui, &profiles.len().to_string(), theme::Tone::Info);
                if !self.management.active {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(theme::primary_button(format!("＋  {}", uu_i18n::text("添加设备"))))
                            .clicked()
                        {
                            self.new_device(None, None);
                        }
                        if icon_button(ui, Icon::Refresh, uu_i18n::text("刷新全部在线状态")).clicked() {
                            self.presence.refresh();
                        }
                        icon_menu(ui, Icon::More, uu_i18n::text("更多"), |ui| {
                            self.library_menu(ui, info, actions)
                        });
                    });
                }
            });
        });
        ui.add_space(10.);
        let width = (self.device_icon_size + INSET * 2.).min(ui.available_width()).max(1.);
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
        let compact = width < 154.;
        let status = self.presence.status(&profile.id);
        let picture_size = vec2((width - INSET * 2.).max(1.), (width - INSET * 2.).max(1.) * 9. / 16.);
        let ink = if status == Status::Offline { p.muted } else { p.text };
        let text_width = (width - 2. * 13. - if compact || managing { 0. } else { 32. }).max(1.);
        let name = single_line(ui, &profile.name, self.device_text_size, ink, text_width);
        let footer_height = name.size().y + if compact { 18. } else { 40. };
        let sense = if managing {
            Sense::click_and_drag()
        } else {
            Sense::click()
        };
        let (rect, response) = ui.allocate_exact_size(vec2(width, INSET + picture_size.y + footer_height), sense);
        let picture = Rect::from_min_size(rect.min + Vec2::splat(INSET), picture_size);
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

        let more = (!managing).then(|| {
            let center = if compact {
                picture.right_top() + vec2(-14., 14.)
            } else {
                pos2(rect.right() - 23., picture.bottom() + footer_height * 0.5)
            };
            let hit = Rect::from_center_size(center, Vec2::splat(if compact { 26. } else { 32. }));
            ui.interact(hit, egui::Id::new(("device-actions", &profile.id)), Sense::click())
        });
        let more_clicked = more.as_ref().is_some_and(Response::clicked);
        let summary = profile
            .route()
            .map(|route| route.destination.label())
            .unwrap_or_else(|_| uu_i18n::text("请选择可用连接方式"));
        let state = uu_i18n::text(match status {
            Status::Online => "在线",
            Status::Offline => "离线",
            Status::Unknown => "状态未知",
        });
        if ui.is_rect_visible(rect) {
            let hover = response.hovered() || more.as_ref().is_some_and(Response::hovered);
            let border = if selected || response.has_focus() {
                Stroke::new(2., p.primary)
            } else if hover {
                Stroke::new(1.5, p.primary.lerp_to_gamma(p.border, 0.35))
            } else {
                Stroke::new(1., p.border)
            };
            let fill = if selected || response.is_pointer_button_down_on() {
                p.tint
            } else if self.dark_background {
                p.card.gamma_multiply(0.96)
            } else {
                p.card
            };
            let painter = ui.painter();
            if !theme::is_animal(ui.visuals()) {
                painter.add(
                    egui::epaint::Shadow {
                        offset: vec2(0., 3.),
                        blur: if hover { 15. } else { 9. },
                        spread: 0.,
                        color: Color32::from_rgba_unmultiplied(12, 45, 79, if hover { 33 } else { 14 }),
                    }
                    .as_shape(rect, 14.),
                );
            }
            painter.rect(rect, 14., fill, border);
            let mut preview = painter.clone();
            if status == Status::Offline {
                preview.multiply_opacity(0.56);
            }
            self.paint_device_picture(&preview, picture, profile);
            if assist {
                let center = picture.left_top() + vec2(15., 15.);
                painter.circle_filled(center, 11., Color32::from_black_alpha(160));
                icon(
                    painter,
                    Rect::from_center_size(center, Vec2::splat(18.)),
                    Icon::Star,
                    Color32::from_rgb(255, 220, 130),
                );
            }
            let x = rect.left() + 13.;
            let origin = pos2(
                if compact {
                    rect.center().x - name.size().x * 0.5
                } else {
                    x
                },
                picture.bottom() + 8.,
            );
            let line_y = origin.y + name.size().y + 3.;
            painter.galley(origin, name, ink);
            if !compact {
                let mut route_x = x;
                if status != Status::Unknown {
                    let color = if status == Status::Online { p.success } else { p.muted };
                    painter.circle_filled(pos2(x + 3., line_y + 7.), 3., color);
                    let status_line = painter.text(
                        pos2(x + 11., line_y),
                        egui::Align2::LEFT_TOP,
                        state,
                        egui::FontId::proportional(12.),
                        color,
                    );
                    route_x = status_line.right() + 10.;
                }
                let route = single_line(ui, summary, 12., p.muted, (text_width - (route_x - x)).max(1.));
                painter.galley(pos2(route_x, line_y), route, p.muted);
            }
            if let Some(more) = &more {
                let show = more.hovered() || more.has_focus();
                if show || compact {
                    painter.rect_filled(more.rect, 8., if show { p.tint } else { p.card });
                }
                if more.has_focus() {
                    painter.rect_stroke(more.rect, 8., Stroke::new(1.5, p.accent));
                }
                icon(painter, more.rect, Icon::More, if show { p.accent } else { p.muted });
            } else if selected {
                let center = picture.right_top() + vec2(-12., 12.);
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

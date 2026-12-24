//! Shared application colors and UI controls for independent extensions.
use eframe::egui::{self, Color32 as C, Pos2, Rect, Response, Stroke, Vec2};
pub const BLUE: C = crate::theme::ACCENT;
pub const INK: C = crate::theme::INK;
pub const MUTED: C = crate::theme::MUTED;
pub const SIDEBAR: C = crate::theme::SIDEBAR;

#[derive(Clone, Copy, Debug)]
pub enum Icon {
    Image {
        id: &'static str,
        bytes: &'static [u8],
    },
    Desktop,
    Globe,
    Extension,
    Picture,
    Exit,
    Grid,
    Settings,
    Refresh,
    Close,
    Min,
    Max,
    Play,
    Folder,
    Terminal,
    Link,
    Person,
    Star,
    Clock,
    Info,
    Volume,
    Muted,
    Keyboard,
    Encoding,
    SelectAll,
    Trash,
    More,
    Wrench,
    File,
    Copy,
    Eye { hidden: bool },
    Edit,
    Chat,
}
pub fn icon(p: &egui::Painter, rect: Rect, kind: Icon, color: C) {
    let r = Rect::from_center_size(rect.center(), Vec2::splat(18.0));
    let pt = |x: f32, y: f32| Pos2::new(r.left() + x, r.top() + y);
    let stroke = Stroke::new(1.5, color);
    let line = |a: (f32, f32), b: (f32, f32)| {
        p.line_segment([pt(a.0, a.1), pt(b.0, b.1)], stroke);
    };
    match kind {
        Icon::Edit => {
            p.add(egui::Shape::closed_line(vec![
                pt(2., 16.), pt(3., 11.7), pt(12.5, 2.2), pt(13.5, 1.9),
                pt(16.1, 4.5), pt(15.8, 5.5), pt(6.3, 15.),
            ], stroke));
            line((10.5, 4.2), (13.8, 7.5));
        }
        Icon::Chat => {
            p.add(egui::Shape::closed_line(vec![
                pt(2.5, 3.0), pt(15.5, 3.0), pt(16.5, 4.0), pt(16.5, 12.0),
                pt(15.5, 13.0), pt(7.5, 13.0), pt(4.0, 16.0), pt(4.0, 13.0),
                pt(2.5, 13.0), pt(1.5, 12.0), pt(1.5, 4.0),
            ], stroke));
            for x in [6.0, 9.0, 12.0] {
                p.circle_filled(pt(x, 8.0), 1.0, color);
            }
        }
        Icon::Copy => {
            p.rect_stroke(Rect::from_min_max(pt(2., 5.5), pt(12.5, 16.)), 2., stroke);
            p.add(egui::Shape::line(vec![
                pt(5.5, 3.5), pt(5.8, 2.6), pt(6.8, 2.), pt(14., 2.),
                pt(15.4, 2.6), pt(16., 4.), pt(16., 11.), pt(15.5, 12.), pt(14.5, 12.5),
            ], stroke));
        }
        Icon::Eye { hidden } => {
            let outline = |side: f32| {
                p.add(egui::epaint::CubicBezierShape::from_points_stroke(
                    [pt(1., 9.), pt(5., 9. + side * 7.6), pt(13., 9. + side * 7.6), pt(17., 9.)],
                    false, C::TRANSPARENT, stroke,
                ));
            };
            outline(-1.);
            outline(1.);
            p.circle_stroke(r.center(), 2.6, stroke);
            if hidden { line((2., 2.), (16., 16.)); }
        }
        Icon::More => {
            for x in [4., 9., 14.] { p.circle_filled(pt(x, 9.), 1.3, color); }
        }
        Icon::Wrench => {
            // Closed-contour open-end wrench with rounded handle and symmetrical C-jaw.
            p.add(egui::Shape::closed_line(vec![
                pt(13.8, 2.2), pt(11.5, 4.5), pt(11.8, 6.2), pt(13.5, 6.5),
                pt(15.8, 4.2), pt(16.0, 6.5), pt(15.1, 8.9), pt(12.9, 9.7),
                pt(11.2, 9.2), pt(5.1, 15.3), pt(3.5, 15.8), pt(2.2, 14.5),
                pt(2.7, 12.9), pt(8.8, 6.8), pt(8.3, 5.1), pt(9.1, 2.9),
                pt(11.5, 2.0),
            ], stroke));
            p.circle_filled(pt(4.0, 14.0), 0.85, color);
        }
        Icon::SelectAll => {
            p.rect_stroke(Rect::from_min_max(pt(2., 2.), pt(16., 16.)), 3., stroke);
            line((5., 9.), (8., 12.));
            line((8., 12.), (13., 6.));
        }
        Icon::Trash => {
            line((3., 5.), (15., 5.)); line((6., 2.), (12., 2.));
            p.rect_stroke(Rect::from_min_max(pt(5., 5.), pt(13., 16.)), 2., stroke);
            line((8., 8.), (8., 13.)); line((10., 8.), (10., 13.));
        }
        Icon::Image { id, bytes } => {
            let key = egui::Id::new(("extension-icon", id));
            let ctx = p.ctx();
            let cached = ctx.data_mut(|data| data.get_temp::<egui::TextureHandle>(key));
            let texture = cached.or_else(|| {
                let image = image::load_from_memory(bytes).ok()?.into_rgba8();
                let texture = ctx.load_texture(
                    id,
                    egui::ColorImage::from_rgba_unmultiplied(
                        [image.width() as usize, image.height() as usize],
                        image.as_raw(),
                    ),
                    egui::TextureOptions::LINEAR,
                );
                ctx.data_mut(|data| data.insert_temp(key, texture.clone()));
                Some(texture)
            });
            if let Some(texture) = texture {
                p.image(
                    texture.id(),
                    rect.shrink(5.),
                    Rect::from_min_max(Pos2::ZERO, egui::pos2(1., 1.)),
                    C::WHITE,
                );
            }
        }
        Icon::Keyboard => {
            p.rect_stroke(
                Rect::from_min_max(pt(1.0, 4.0), pt(17.0, 14.0)),
                2.0,
                stroke,
            );
            for y in [7.0, 10.0] {
                for x in [4.0, 7.0, 10.0, 13.0] {
                    p.circle_filled(pt(x, y), 0.7, color);
                }
            }
            line((6.0, 12.0), (12.0, 12.0));
        }
        Icon::Encoding => {
            p.rect_stroke(
                Rect::from_min_max(pt(4.0, 4.0), pt(14.0, 14.0)),
                2.0,
                stroke,
            );
            for v in [6.0, 9.0, 12.0] {
                line((v, 1.0), (v, 4.0));
                line((v, 14.0), (v, 17.0));
                line((1.0, v), (4.0, v));
                line((14.0, v), (17.0, v));
            }
        }
        Icon::Volume | Icon::Muted => {
            p.add(egui::Shape::closed_line(
                vec![
                    pt(2.0, 7.0),
                    pt(5.0, 7.0),
                    pt(9.0, 3.0),
                    pt(9.0, 15.0),
                    pt(5.0, 11.0),
                    pt(2.0, 11.0),
                ],
                stroke,
            ));
            if matches!(kind, Icon::Muted) {
                line((12.0, 6.0), (17.0, 12.0));
                line((12.0, 12.0), (17.0, 6.0));
            } else {
                for radius in [4.0, 7.0] {
                    let points = (0..=8)
                        .map(|step| {
                            let angle = -0.8 + step as f32 * 0.2;
                            pt(9.0, 9.0) + egui::vec2(angle.cos(), angle.sin()) * radius
                        })
                        .collect();
                    p.add(egui::Shape::line(points, stroke));
                }
            }
        }
        Icon::Globe => {
            p.circle_stroke(r.center(), 8.0, stroke);
            line((1.0, 9.0), (17.0, 9.0));
            for axis in [false, true] {
                let points = (0..=32)
                    .map(|i| {
                        let angle = i as f32 * std::f32::consts::TAU / 32.0;
                        if axis {
                            pt(9.0 + 7.5 * angle.cos(), 9.0 + 3.4 * angle.sin())
                        } else {
                            pt(9.0 + 3.4 * angle.cos(), 9.0 + 7.5 * angle.sin())
                        }
                    })
                    .collect();
                p.add(egui::Shape::closed_line(points, stroke));
            }
        }
        Icon::Extension => {
            p.rect_stroke(r.shrink(2.), 3., stroke);
            line((5., 9.), (13., 9.));
            line((9., 5.), (9., 13.));
        }
        Icon::Info => {
            p.circle_stroke(r.center(), 7.0, stroke);
            p.circle_filled(pt(9.0, 5.0), 0.9, color);
            line((9.0, 8.0), (9.0, 13.0));
        }
        Icon::Exit => {
            line((8.0, 2.0), (2.0, 2.0));
            line((2.0, 2.0), (2.0, 16.0));
            line((2.0, 16.0), (8.0, 16.0));
            line((7.0, 9.0), (17.0, 9.0));
            line((13.0, 5.0), (17.0, 9.0));
            line((17.0, 9.0), (13.0, 13.0));
        }
        Icon::Picture => {
            p.rect_stroke(
                Rect::from_min_max(pt(1.0, 2.0), pt(17.0, 16.0)),
                2.0,
                stroke,
            );
            p.circle_stroke(pt(6.0, 6.0), 1.5, stroke);
            line((2.0, 14.0), (8.0, 9.0));
            line((8.0, 9.0), (11.0, 12.0));
            line((11.0, 12.0), (14.0, 9.0));
            line((14.0, 9.0), (17.0, 12.0));
        }
        Icon::Desktop => {
            p.rect_stroke(
                Rect::from_min_max(pt(1.0, 2.0), pt(17.0, 13.0)),
                2.0,
                stroke,
            );
            line((9.0, 13.0), (9.0, 16.0));
            line((5.0, 17.0), (13.0, 17.0));
        }
        Icon::Grid => {
            for x in [1.0, 10.0] {
                for y in [1.0, 10.0] {
                    p.rect_stroke(Rect::from_min_size(pt(x, y), Vec2::splat(6.0)), 1.0, stroke);
                }
            }
        }
        Icon::Settings => {
            let mut points = Vec::with_capacity(32);
            for tooth in 0..8 {
                for (offset, radius) in [(-0.35, 6.0), (-0.20, 8.0), (0.20, 8.0), (0.35, 6.0)] {
                    let angle = (tooth as f32 + offset) * std::f32::consts::TAU / 8.0;
                    points.push(r.center() + egui::vec2(angle.cos(), angle.sin()) * radius);
                }
            }
            p.add(egui::Shape::closed_line(points, stroke));
            p.circle_stroke(r.center(), 2.6, stroke);
        }
        Icon::Refresh => {
            for side in [1., -1.] {
                let point = |x: f32, y: f32| pt(9. + side * x, 9. + side * y);
                p.add(egui::epaint::CubicBezierShape::from_points_stroke(
                    [point(-6.7, -1.3), point(-5., -8.8), point(3.5, -8.2), point(6.6, -2.5)],
                    false, C::TRANSPARENT, stroke,
                ));
                p.add(egui::Shape::line(vec![
                    point(6.6, -6.8), point(6.6, -2.5), point(2.3, -2.5),
                ], stroke));
            }
        }
        Icon::Close => {
            line((3.0, 3.0), (15.0, 15.0));
            line((15.0, 3.0), (3.0, 15.0));
        }
        Icon::Min => line((3.0, 9.0), (15.0, 9.0)),
        Icon::Max => {
            p.rect_stroke(
                Rect::from_min_max(pt(3.0, 3.0), pt(15.0, 15.0)),
                0.0,
                stroke,
            );
        }
        Icon::Play => {
            p.rect_stroke(r.shrink(1.0), 3.0, stroke);
            p.add(egui::Shape::closed_line(
                vec![pt(7.0, 5.0), pt(13.0, 9.0), pt(7.0, 13.0)],
                stroke,
            ));
        }
        Icon::File => {
            p.add(egui::Shape::closed_line(
                vec![pt(3., 1.), pt(10., 1.), pt(15., 6.), pt(15., 17.), pt(3., 17.)],
                stroke,
            ));
            line((10., 1.), (10., 6.));
            line((10., 6.), (15., 6.));
            line((6., 10.), (12., 10.));
            line((6., 13.), (10., 13.));
        }
        Icon::Folder => {
            p.rect_stroke(
                Rect::from_min_max(pt(1.0, 5.0), pt(17.0, 16.0)),
                2.0,
                stroke,
            );
            line((1.0, 5.0), (1.0, 2.0));
            line((1.0, 2.0), (7.0, 2.0));
            line((7.0, 2.0), (10.0, 5.0));
        }
        Icon::Terminal => {
            p.rect_stroke(r.shrink(1.0), 3.0, stroke);
            line((4.0, 6.0), (7.0, 9.0));
            line((7.0, 9.0), (4.0, 12.0));
            line((10.0, 12.0), (14.0, 12.0));
        }
        Icon::Link => {
            p.rect_stroke(Rect::from_min_max(pt(1.0, 3.0), pt(6.0, 15.0)), 2.0, stroke);
            p.rect_stroke(
                Rect::from_min_max(pt(12.0, 3.0), pt(17.0, 15.0)),
                2.0,
                stroke,
            );
            line((6.0, 9.0), (12.0, 9.0));
        }
        Icon::Person => {
            p.circle_stroke(pt(9.0, 5.0), 3.0, stroke);
            p.rect_stroke(
                Rect::from_min_max(pt(3.0, 11.0), pt(15.0, 17.0)),
                3.0,
                stroke,
            );
        }
        Icon::Clock => {
            p.circle_stroke(r.center(), 7.0, stroke);
            line((9.0, 4.0), (9.0, 9.0));
            line((9.0, 9.0), (13.0, 11.0));
        }
        Icon::Star => {
            let points = (0..10)
                .map(|i| {
                    let a = i as f32 * std::f32::consts::PI / 5.0 - std::f32::consts::FRAC_PI_2;
                    let radius = if i % 2 == 0 { 8.0 } else { 3.5 };
                    r.center() + egui::vec2(a.cos(), a.sin()) * radius
                })
                .collect();
            p.add(egui::Shape::closed_line(points, stroke));
        }
    }
}
pub fn icon_button(ui: &mut egui::Ui, kind: Icon, tip: &str) -> Response {
    icon_button_selected(ui, kind, tip, false)
}
pub fn icon_button_selected(ui: &mut egui::Ui, kind: Icon, tip: &str, selected: bool) -> Response {
    icon_button_tinted(ui, kind, tip, selected, ui.visuals().text_color())
}

pub fn icon_button_tinted(
    ui: &mut egui::Ui,
    kind: Icon,
    tip: &str,
    selected: bool,
    tint: C,
) -> Response {
    let response = ui.add(
        crate::theme::toolbar_button("", crate::theme::ButtonKind::Ghost)
            .selected(selected)
            .min_size(Vec2::splat(crate::theme::TOOLBAR_FACE)),
    );
    let rect = crate::theme::toolbar_face_rect(ui, &response);
    let palette = crate::theme::palette(ui.visuals());
    let color = if !ui.is_enabled() {
        palette.muted
    } else if selected {
        palette.accent
    } else {
        tint
    };
    icon(ui.painter(), rect, kind, color);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), tip));
    response.on_hover_text(tip)
}

/// Shared interaction surface for custom icon buttons with semantic tint.
pub fn ghost_background(ui: &egui::Ui, response: &Response, selected: bool) {
    let palette = crate::theme::palette(ui.visuals());
    let fill = if !ui.is_enabled() {
        C::TRANSPARENT
    } else if response.is_pointer_button_down_on() {
        palette.pressed
    } else if response.hovered() || response.has_focus() {
        palette.hover
    } else if selected {
        palette.tint
    } else {
        C::TRANSPARENT
    };
    ui.painter()
        .rect_filled(response.rect, crate::theme::RADIUS, fill);
}

pub fn icon_label_button(ui: &mut egui::Ui, kind: Icon, label: &str) -> Response {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let text = ui
        .painter()
        .layout_no_wrap(label.into(), font, ui.visuals().text_color());
    let response = ui.add(
        crate::theme::toolbar_button("", crate::theme::ButtonKind::Ghost)
            .min_size(egui::vec2(30. + text.size().x, crate::theme::TOOLBAR_FACE)),
    );
    let face = crate::theme::toolbar_face_rect(ui, &response);
    let color = if ui.is_enabled() {
        ui.visuals().text_color()
    } else {
        crate::theme::palette(ui.visuals()).muted
    };
    icon(
        ui.painter(),
        Rect::from_center_size(
            egui::pos2(face.left() + 12., face.center().y),
            Vec2::splat(18.),
        ),
        kind,
        color,
    );
    ui.painter().galley_with_override_text_color(
        egui::pos2(face.left() + 26., face.center().y - text.size().y * 0.5),
        text,
        color,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    response
}

/// A font-independent icon with egui's native menu, focus and keyboard behavior.
pub fn icon_menu<R>(ui: &mut egui::Ui, kind: Icon, tip: &str, contents: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<Option<R>> {
    let mut result = egui::menu::menu_custom_button(ui, egui::Button::new("").frame(false).min_size(Vec2::splat(28.)), contents);
    ghost_background(ui, &result.response, result.inner.is_some());
    icon(ui.painter(), result.response.rect, kind, ui.style().interact(&result.response).fg_stroke.color);
    result.response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), tip));
    result.response = result.response.on_hover_text(tip);
    result
}

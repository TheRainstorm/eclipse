//! A ball and its panel have separate native lifetimes and share no stream resources.
use eframe::egui::{self, Pos2, Rect, Vec2};
use uu_plugin_sdk::ui::{icon_button, Icon};
mod desktop;
use desktop::WorkArea;

const BALL: f32 = 64.;
const PANEL: Vec2 = egui::vec2(420., 480.);

#[derive(Clone, Copy, Default)]
pub(crate) struct Summary {
    pub devices: usize,
    pub paused: bool,
}

#[derive(Default)]
pub(crate) struct Floating {
    open: bool,
    expanded: bool,
    focus: bool,
    reanchor: bool,
    // Only a newly created viewport consumes a requested position. Subsequent
    // parent repaints never replay it over a mouse move or window resize.
    pending_origin: Option<Pos2>,
    pending_scale: Option<f32>,
    ball_origin: Option<Pos2>,
    panel_size: Option<Vec2>,
    return_anchor: Vec2,
    gesture: Gesture,
}
impl Floating {
    /// Tray and page commands always reveal the panel. Only the shortcut
    /// toggles it, and a collapsed ball counts as a hidden panel.
    pub fn toggle(&mut self) {
        if self.expanded {
            self.close();
        } else {
            self.open();
        }
    }

    pub fn open(&mut self) {
        self.open = true;
        self.expanded = true;
        self.focus = true;
        self.reanchor = true;
    }
    fn place_open_panel(&mut self, work: Option<WorkArea>) {
        if !std::mem::take(&mut self.reanchor) {
            return;
        }
        self.pending_origin = None;
        self.pending_scale = None;
        let Some(work) = work else { return; }; // Leave placement to the compositor.
        let size = self.panel_size.unwrap_or(PANEL).min(work.rect.size() / work.scale);
        let ball = self.ball_origin.filter(|origin| work.rect.contains(*origin));
        self.ball_origin = ball;
        let (origin, anchor) = match ball {
            Some(origin) => {
                let ball = work.fit(origin, Vec2::splat(BALL));
                let panel = work.fit(egui::pos2(ball.right() - size.x * work.scale, ball.top()), size);
                (panel.min, anchor_fraction(ball, panel))
            }
            None => (initial_origin(work, size), egui::vec2(1., 0.)),
        };
        self.return_anchor = anchor;
        self.panel_size = Some(size);
        self.pending_origin = Some(origin);
        self.pending_scale = Some(work.scale);
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        summary: Summary,
        mut contents: impl FnMut(&mut egui::Ui),
    ) {
        if !self.open {
            return;
        }
        if self.reanchor {
            if let Some(window) = eframe::viewport_window(ctx) {
                let zoom = ctx.zoom_factor();
                // The native pointer identifies the requested monitor even
                // when the launcher is hidden or has no tray.
                let target = desktop::pointer().and_then(|pt| desktop::work_at(&window, pt, zoom))
                    .or_else(|| {
                        let visible = window.is_visible() != Some(false) && window.is_minimized() != Some(true);
                        visible.then(|| desktop::outer(&window)).flatten()
                            .and_then(|rect| desktop::work_at(&window, rect.center(), zoom))
                    })
                    .or_else(|| desktop::fallback_work(&window, zoom));
                self.place_open_panel(target);
            }
        }
        let id = egui::ViewportId::from_hash_of(if self.expanded {
            "host-session-panel"
        } else {
            "host-session-ball"
        });
        let size = if self.expanded {
            self.panel_size.unwrap_or(PANEL)
        } else {
            Vec2::splat(BALL)
        };
        let mut builder = egui::ViewportBuilder::default()
            .with_title(uu_i18n::text("悬浮会话中心 · Eclipse"))
            .with_inner_size(size)
            .with_decorations(false)
            .with_transparent(true)
            .with_taskbar(false)
            .with_resizable(self.expanded)
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            .with_active(self.expanded);
        if self.expanded {
            builder = builder.with_min_inner_size([320., 240.]);
        }
        // A non-resizable ball needs no pixel-sized min/max constraints.
        // Windows can then rescale it to 64 UI points when its monitor changes.
        if let Some(origin) = self.pending_origin {
            // A hint for creation; the actual child HWND is placed in physical
            // pixels below once its destination DPI and work area are known.
            let scale = self.pending_scale.unwrap_or_else(|| ctx.pixels_per_point());
            builder = builder.with_position(origin / scale);
        }
        if std::mem::take(&mut self.focus) {
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Minimized(false));
            if self.expanded {
                ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
            }
        }
        ctx.show_viewport_immediate(id, builder, |ctx, _| {
            let window = eframe::viewport_window(ctx);
            if let (Some(origin), Some(window)) = (self.pending_origin, window.as_deref()) {
                if let Some(work) = desktop::work_at(window, origin, ctx.zoom_factor()) {
                    let fitted = work.fit(origin, size);
                    desktop::move_to(window, fitted.min);
                    if !self.expanded {
                        self.ball_origin = Some(fitted.min);
                    }
                }
                self.pending_origin = None;
                self.pending_scale = None;
            }
            let escape = !ctx.memory(|m| m.any_popup_open())
                && ctx.input(|i| i.focused && i.key_pressed(egui::Key::Escape));
            let before = self.expanded;
            if self.expanded {
                crate::window::resize_border(ctx, false);
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(crate::theme::palette(&ctx.style().visuals).base)
                            .stroke(egui::Stroke::new(
                                1.,
                                crate::theme::palette(&ctx.style().visuals).border,
                            ))
                            .rounding(12.)
                            .inner_margin(12.),
                    )
                    .show(ctx, |ui| {
                        self.header(ui, summary.devices);
                        ui.add_space(8.);
                        egui::ScrollArea::vertical().show(ui, |ui| contents(ui));
                    });
            } else {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        let response = ball(ui, summary);
                        let threshold = ctx.options(|options| options.input_options.max_click_dist);
                        let motion = ctx.input(|input| {
                            self.gesture.update(response.rect, &input.events, threshold)
                        });
                        if let Some(grab) = motion.grab {
                            let desktop_move = window.as_deref().and_then(|window| {
                                desktop::outer(window)?;
                                let pointer = desktop::pointer()?;
                                let work = desktop::work_at(window, pointer, ctx.zoom_factor())?;
                                let origin = work
                                    .fit(pointer - grab * BALL * work.scale, Vec2::splat(BALL))
                                    .min;
                                desktop::move_to(window, origin);
                                self.ball_origin = Some(origin);
                                Some(())
                            });
                            if desktop_move.is_none() && motion.started && self.gesture.dragging {
                                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                            }
                        }
                        if response.clicked() && !motion.suppress_click {
                            self.expanded = true;
                        }
                    });
            }
            if escape || ctx.input(|input| input.viewport().close_requested()) {
                self.close();
            }
            // The expanded panel belongs to the native window manager until it
            // closes or folds back. Only the trigger needs ongoing edge clamping.
            let track_position = self.open && ((!before && !self.gesture.dragging) || (before && !self.expanded));
            if let Some((window, outer, work)) =
                window.as_deref().filter(|_| track_position).and_then(|w| {
                    let outer = desktop::outer(w)?;
                    Some((
                        w,
                        outer,
                        desktop::work_at(w, outer.center(), ctx.zoom_factor())?,
                    ))
                })
            {
                if !before {
                    let fitted = work.fit(outer.min, Vec2::splat(BALL));
                    if self.open && !self.expanded {
                        desktop::move_to(window, fitted.min);
                    }
                    self.ball_origin = Some(fitted.min);
                    if self.expanded {
                        let size = self
                            .panel_size
                            .unwrap_or(PANEL)
                            .min(work.rect.size() / work.scale);
                        self.panel_size = Some(size);
                        let panel = work.fit(
                            egui::pos2(outer.right() - size.x * work.scale, outer.top()),
                            size,
                        );
                        self.return_anchor = anchor_fraction(fitted, panel);
                        self.pending_origin = Some(panel.min);
                        self.pending_scale = Some(work.scale);
                    }
                } else if before && !self.expanded {
                    self.panel_size = Some(outer.size() / work.scale);
                    let room = (outer.size() - Vec2::splat(BALL * work.scale)).max(Vec2::ZERO);
                    self.ball_origin = Some(
                        work.fit(outer.min + room * self.return_anchor, Vec2::splat(BALL))
                            .min,
                    );
                    self.pending_scale = Some(work.scale);
                }
            }
            if self.open && !self.expanded && before {
                self.pending_origin = self.ball_origin;
            }
            if before != self.expanded {
                self.gesture = Gesture::default();
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
            if !self.open {
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
        });
        ctx.request_repaint_after(std::time::Duration::from_millis(750));
    }
    fn header(&mut self, ui: &mut egui::Ui, devices: usize) {
        ui.horizontal(|ui| {
            let title = ui.add_sized(
                egui::vec2((ui.available_width() - 76.).max(1.), 30.),
                egui::Label::new(
                    egui::RichText::new(uu_i18n::format!("会话中心 · {} 台设备", devices))
                        .strong(),
                )
                .truncate()
                .sense(egui::Sense::drag()),
            );
            if title.drag_started() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, Icon::Close, uu_i18n::text("关闭悬浮球")).clicked() {
                    self.close();
                }
                if icon_button(ui, Icon::Min, uu_i18n::text("收起为悬浮球")).clicked() {
                    self.expanded = false;
                }
            });
        });
    }
    fn close(&mut self) {
        self.open = false;
        self.expanded = false;
        self.focus = false;
        self.reanchor = false;
        self.ball_origin = None;
        self.pending_origin = None;
        self.pending_scale = None;
        self.gesture = Gesture::default();
    }
}

pub(crate) fn ball(ui: &mut egui::Ui, summary: Summary) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(BALL), egui::Sense::click_and_drag());
    let p = crate::theme::palette(ui.visuals());
    let center = rect.center();
    let body = Rect::from_center_size(center, Vec2::splat(46.));
    let shadow = egui::epaint::Shadow {
        offset: egui::vec2(0., 2.),
        blur: 5.,
        spread: 0.,
        color: egui::Color32::from_black_alpha(if ui.visuals().dark_mode { 95 } else { 54 }),
    };
    ui.painter().add(shadow.as_shape(body, 14.));
    let texture = crate::brand::logo_texture(ui.ctx());
    egui::Image::new(&texture).rounding(14.).paint_at(ui, body);
    let stroke = if response.hovered() || response.has_focus() {
        p.accent
    } else {
        p.control_border
    };
    ui.painter()
        .rect_stroke(body, 14., egui::Stroke::new(1., stroke));
    if summary.devices > 0 || summary.paused {
        let count = if summary.devices > 99 {
            "99+".to_owned()
        } else {
            summary.devices.to_string()
        };
        let text = ui.painter().layout_no_wrap(
            count,
            egui::FontId::proportional(11.),
            if summary.paused {
                p.warning
            } else {
                p.primary_text
            },
        );
        let pause_width = if summary.paused { 9. } else { 0. };
        let width = (text.size().x + pause_width + 9.).max(17.);
        let badge = Rect::from_min_size(
            egui::pos2(rect.right() - width - 3., body.bottom() - 11.),
            egui::vec2(width, 17.),
        );
        ui.painter().rect(
            badge,
            8.5,
            if summary.paused {
                p.warning_bg
            } else {
                p.primary
            },
            egui::Stroke::new(1., if summary.paused { p.warning } else { p.card }),
        );
        if summary.paused {
            let top = badge.center().y - 3.;
            for dx in [4.5, 8.] {
                ui.painter().rect_filled(
                    Rect::from_min_size(egui::pos2(badge.left() + dx, top), egui::vec2(1.75, 6.)),
                    0.75,
                    p.warning,
                );
            }
        }
        let at = badge.center() - text.size() / 2. + egui::vec2(pause_width / 2., 0.);
        ui.painter().galley(at, text, p.primary_text);
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            uu_i18n::text("展开会话中心"),
        )
    });
    let cursor = if response.dragged() {
        egui::CursorIcon::Grabbing
    } else {
        egui::CursorIcon::Grab
    };
    response.on_hover_cursor(cursor)
}

// Remember where the ball sat within the fitted panel. At a work-area edge the
// panel can be shifted far from the ball; collapsing must return to the ball.
fn anchor_fraction(ball: Rect, panel: Rect) -> Vec2 {
    ((ball.min - panel.min) / (panel.size() - ball.size()).max(Vec2::splat(1.)))
        .clamp(Vec2::ZERO, Vec2::splat(1.))
}

fn initial_origin(work: WorkArea, size_points: Vec2) -> Pos2 {
    let at = egui::pos2(
        work.rect.right() - (size_points.x + 20.) * work.scale,
        work.rect.top() + work.rect.height() * 0.3,
    );
    work.fit(at, size_points).min
}

#[derive(Default)]
struct Gesture {
    press: Option<Pos2>,
    dragging: bool,
    discard_release: bool,
}
#[derive(Default)]
struct Motion {
    grab: Option<Vec2>,
    started: bool,
    suppress_click: bool,
}
impl Gesture {
    fn update(&mut self, rect: Rect, events: &[egui::Event], threshold: f32) -> Motion {
        let mut motion = Motion {
            suppress_click: self.dragging || self.discard_release,
            ..Motion::default()
        };
        for event in events {
            match event {
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } => {
                    self.discard_release = false;
                    motion.suppress_click = false;
                    self.press = rect.contains(*pos).then_some(*pos);
                    self.dragging = false;
                }
                egui::Event::PointerMoved(pos)
                | egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    ..
                } => {
                    if let Some(press) = self.press {
                        if !self.dragging && press.distance(*pos) > threshold {
                            self.dragging = true;
                            motion.started = true;
                        }
                        if self.dragging {
                            motion.grab = Some((press - rect.min) / rect.size());
                            motion.suppress_click = true;
                        }
                    }
                    if matches!(event, egui::Event::PointerButton { .. }) {
                        *self = Self::default();
                    }
                }
                egui::Event::WindowFocused(false) => {
                    motion.grab = None;
                    motion.suppress_click = true;
                    self.discard_release |= self.press.take().is_some();
                    self.dragging = false;
                }
                _ => {}
            }
        }
        motion
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn button(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn click_jitter_and_long_hold_do_not_move_the_window() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(BALL));
        let pos = rect.center();
        let mut gesture = Gesture::default();
        let held = gesture.update(
            rect,
            &[
                button(pos, true),
                egui::Event::PointerMoved(pos + egui::vec2(2., 2.)),
            ],
            6.,
        );
        assert!(!held.started && held.grab.is_none());
        assert!(gesture.update(rect, &[], 6.).grab.is_none());
        let click = gesture.update(rect, &[button(pos, false)], 6.);
        assert!(!click.suppress_click && click.grab.is_none());
    }

    #[test]
    fn leaving_window_then_releasing_suppresses_click_even_in_one_batch() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(BALL));
        let pos = egui::pos2(16., 48.);
        let mut gesture = Gesture::default();
        let drag = gesture.update(
            rect,
            &[
                button(pos, true),
                egui::Event::PointerMoved(egui::pos2(-160., 48.)),
                egui::Event::PointerGone,
                button(pos, false),
            ],
            6.,
        );
        assert_eq!(drag.grab, Some(egui::vec2(0.25, 0.75)));
        assert!(drag.started && drag.suppress_click && !gesture.dragging);
        let next = gesture.update(rect, &[button(pos, true), button(pos, false)], 6.);
        assert!(!next.suppress_click && next.grab.is_none());
    }

    #[test]
    fn focus_loss_abandons_drag_and_late_release_does_not_restart_it() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(BALL));
        let pos = rect.center();
        let mut gesture = Gesture::default();
        let first = gesture.update(
            rect,
            &[
                button(pos, true),
                egui::Event::PointerMoved(pos + egui::vec2(12., 0.)),
            ],
            6.,
        );
        assert!(first.started);
        let cancel = gesture.update(rect, &[egui::Event::WindowFocused(false)], 6.);
        assert!(cancel.suppress_click && cancel.grab.is_none() && !gesture.dragging);
        let late = gesture.update(rect, &[button(pos, false)], 6.);
        assert!(late.grab.is_none() && late.suppress_click);
    }

    #[test]
    fn return_to_exact_ball_position_after_expansion_on_mixed_dpi_and_negative_origins() {
        for work in [
            WorkArea {
                rect: Rect::from_min_size(egui::pos2(40., 0.), egui::vec2(1880., 1040.)),
                scale: 1.,
            },
            WorkArea {
                rect: Rect::from_min_size(egui::pos2(-2560., -300.), egui::vec2(2560., 1368.)),
                scale: 1.5,
            },
        ] {
            for origin in [work.rect.min, work.rect.center(), work.rect.max] {
                let ball = work.fit(origin, Vec2::splat(BALL));
                let panel = work.fit(
                    egui::pos2(ball.right() - PANEL.x * work.scale, ball.top()),
                    PANEL,
                );
                let anchor = anchor_fraction(ball, panel);
                let returned = work.fit(
                    panel.min + (panel.size() - ball.size()) * anchor,
                    Vec2::splat(BALL),
                );
                assert!(work.rect.contains_rect(panel));
                assert!(returned.min.distance(ball.min) < 0.01);
            }
        }
    }

    #[test]
    fn explicit_open_anchors_the_panel_once_and_discards_a_ball_on_another_monitor() {
        let work = WorkArea {
            rect: Rect::from_min_size(egui::pos2(-1920., 0.), egui::vec2(1920., 1030.)),
            scale: 1.25,
        };
        let mut floating = Floating::default();
        floating.ball_origin = Some(egui::pos2(1500., 20.));
        floating.open();
        floating.place_open_panel(Some(work));
        let origin = floating.pending_origin.take().expect("first open places the panel");
        assert!(work.rect.contains(origin));
        assert!(floating.ball_origin.is_none());

        floating.place_open_panel(Some(work));
        assert!(floating.pending_origin.is_none(), "repainting must not reposition a dragged panel");

        let ball = egui::pos2(-100., 50.);
        floating.ball_origin = Some(ball);
        floating.open();
        floating.place_open_panel(Some(work));
        assert_eq!(floating.ball_origin, Some(ball));
        assert_eq!(floating.pending_origin.unwrap().y, ball.y);
    }

    #[test]
    fn initial_origin_places_floating_ball_inside_target_monitor_work_area() {
        let primary = WorkArea { rect: Rect::from_min_size(Pos2::ZERO, egui::vec2(2560., 1400.)), scale: 1.5 };
        let secondary = WorkArea { rect: Rect::from_min_size(egui::pos2(-1920., 0.), egui::vec2(1920., 1040.)), scale: 1.0 };
        for work in [primary, secondary] {
            let origin = initial_origin(work, Vec2::splat(BALL));
            let ball_rect = Rect::from_min_size(origin, Vec2::splat(BALL * work.scale));
            assert!(work.rect.contains_rect(ball_rect));
            let panel_origin = initial_origin(work, PANEL);
            let panel_rect = Rect::from_min_size(panel_origin, PANEL * work.scale);
            assert!(work.rect.contains_rect(panel_rect));
        }
    }

    #[test]
    fn shortcut_alternates_without_changing_explicit_open_or_leaving_a_ball() {
        let mut floating = Floating::default();
        floating.toggle();
        assert!(floating.open && floating.expanded && floating.focus);
        floating.open();
        assert!(floating.expanded, "explicit open is idempotent");
        floating.toggle();
        assert!(!floating.open && !floating.expanded && !floating.reanchor && !floating.focus);
        floating.open();
        floating.expanded = false;
        floating.toggle();
        assert!(floating.open && floating.expanded && floating.reanchor);
        floating.toggle();
        assert!(!floating.open);
    }

    #[test]
    fn close_clears_cached_origin_so_next_open_reanchors() {
        let mut floating = Floating::default();
        floating.ball_origin = Some(egui::pos2(2400., 400.));
        floating.open();
        assert!(floating.reanchor);
        assert!(floating.open && floating.expanded);
        floating.close();
        assert!(floating.ball_origin.is_none());
        assert!(floating.pending_origin.is_none());
        assert!(!floating.open && !floating.expanded);
    }
}

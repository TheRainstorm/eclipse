//! Shared host/extension UI palette and accessibility rules.
pub use uu_plugin_sdk::theme::*;

use eframe::egui::{self, ThemePreference};

pub const DEFAULT_PREFERENCE: ThemePreference = ThemePreference::Light;
pub(super) const BOLD_FONT_FAMILY:&str="eclipse.bold";
pub(super) fn bold_font(ui: &egui::Ui, size: f32) -> egui::FontId {
    let bold = egui::FontFamily::Name(BOLD_FONT_FAMILY.into());
    let family = if ui.fonts(|fonts| fonts.families().contains(&bold)) {
        bold
    } else {
        egui::TextStyle::Button.resolve(ui.style()).family
    };
    egui::FontId::new(size, family)
}

pub(super) fn section_title(ui: &mut egui::Ui, title: &str) -> egui::Response {
    let text = egui::RichText::new(title).font(bold_font(ui, FONT_SECTION)).color(palette(ui.visuals()).text);
    ui.add(egui::Label::new(text).wrap())
}

/// Constrain the whole frame, including its title and padding, to the viewport.
/// An initial position (instead of an anchor) keeps ordinary dialogs draggable.
pub(super) fn dialog<'a>(
    ctx: &egui::Context,
    id: &'static str,
    open: &'a mut bool,
    title: &str,
    preferred: egui::Vec2,
) -> egui::Window<'a> {
    let screen = ctx.screen_rect();
    let margin = if screen.width() < 480. || screen.height() < 520. { 6. } else { 16. };
    let bounds = screen.shrink(margin);
    let padding = egui::vec2(36., 100.);
    let max = (bounds.size() - padding).max(egui::vec2(240., 120.));
    let initial = preferred.min(max);
    let family = egui::FontFamily::Name(BOLD_FONT_FAMILY.into());
    let title = egui::RichText::new(title).size(18.);
    let title = if ctx.fonts(|fonts| fonts.families().contains(&family)) {
        title.family(family)
    } else {
        title.strong()
    };
    crate::ui::back::window(ctx, id, title, open)
        .collapsible(false)
        .resizable(true)
        .min_width(320_f32.min(max.x))
        .max_size(max)
        .default_size(initial)
        .default_pos(bounds.center() - (initial + padding) * 0.5)
        .constrain_to(bounds)
}

/// An auto-sized dialog starts at zero requested height. Offer its scroll
/// area the full safe height, then shrink to the form or the user's resize.
pub(super) fn dialog_body(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    let height = (ui.ctx().screen_rect().height() - 136.).max(110.);
    ui.set_min_height(ui.available_height());
    ui.set_max_height(height);
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .show(ui, body);
}

/// Keep the default keyboard order (field, then action). Reserve the button's
/// own text and theme padding before deciding how wide the field can be.
pub(super) fn field_with_action(
    ui: &mut egui::Ui,
    action: &str,
    enabled: bool,
    field: impl FnOnce(&mut egui::Ui, f32),
) -> egui::Response {
    let (label, padding) = if is_animal(ui.visuals()) {
        (egui::WidgetText::from(action).strong(), 40.)
    } else {
        (egui::WidgetText::from(action), 24.)
    };
    let text_width = label.into_galley(
        ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Button
    ).size().x;
    let width = ui.available_width() - ui.spacing().item_spacing.x - text_width.ceil() - padding;
    if width < 154. {
        field(ui, ui.available_width());
        return ui.add_enabled(enabled, secondary_button(action));
    }
    ui.horizontal(|ui| {
        field(ui, width);
        ui.add_enabled(enabled, secondary_button(action))
    }).inner
}

pub(super) fn dialog_actions(ui: &mut egui::Ui, actions: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), CONTROL_HEIGHT),
        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
        actions,
    );
}

/// One focusable target per section. Stack the icon above the caption
/// before wrapping whole sections, keeping the keyboard group intact.
pub(super) fn section_tabs<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    value: &mut T,
    tabs: &[(T, uu_plugin_sdk::ui::Icon, &str)],
) {
    use egui::{pos2, vec2, Align2, Rect, Sense, Stroke, WidgetInfo, WidgetType};
    let p = *palette(ui.visuals());
    let font = bold_font(ui, 15.);
    let widest = tabs.iter().map(|(_, _, title)| {
        ui.painter().layout_no_wrap((*title).into(), font.clone(), p.text).size().x
    }).fold(0., f32::max);
    let gap = 8.;
    let width = ui.available_width();
    let capacity = (((width + gap) / (widest + 20. + gap)) as usize).max(1);
    let rows = tabs.len().div_ceil(capacity);
    let columns = tabs.len().div_ceil(rows);
    let stacked = (width + gap) / columns as f32 - gap < widest + 62.;
    let height = if stacked { 62. } else { 56. };
    let (area, _) = ui.allocate_exact_size(vec2(width, (height + gap) * rows as f32 - gap), Sense::hover());
    for (i, &(tab, icon, title)) in tabs.iter().enumerate() {
        let row = i / columns;
        let count = columns.min(tabs.len() - row * columns);
        let step = (width + gap) / count as f32;
        let origin = area.min + vec2((i % columns) as f32 * step, row as f32 * (height + gap));
        let rect = Rect::from_min_size(origin, vec2(step - gap, height));
        let response = ui.interact(rect, ui.id().with(("service-tab", i)), Sense::click());
        let key = island::choices::selection_by_key(ui, &response, "service-tabs");
        if response.clicked() || key { *value = tab; }
        let selected = *value == tab;
        response.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, ui.is_enabled(), selected, title));
        let hover = response.hovered();
        let fill = match (selected, hover) {
            (true, true) => p.primary_hover,
            (true, false) => p.primary,
            (false, true) => p.tint,
            (false, false) => p.card,
        };
        let fg = if selected { p.primary_text } else { p.text };
        let edge = if selected { fill } else if hover { p.accent } else { p.border };
        let painter = ui.painter();
        painter.rect(rect.shrink(0.5), 11., fill, Stroke::new(1., edge));
        if response.has_focus() {
            painter.rect_stroke(rect.shrink(3.), 9., Stroke::new(1.5, if selected { fg } else { p.accent }));
        }
        let c = rect.center();
        let w = painter.layout_no_wrap(title.into(), font.clone(), fg).size().x;
        let (symbol, caption) = if stacked {
            (c - vec2(0., 12.), c + vec2(0., 12.))
        } else {
            (pos2(c.x - w * 0.5 - 5., c.y), c + vec2(21., 0.))
        };
        if !stacked && !selected { painter.circle_filled(symbol, 16., if hover { p.card } else { p.tint }); }
        uu_plugin_sdk::ui::icon(painter, Rect::from_center_size(symbol, vec2(20., 20.)), icon, if selected { fg } else { p.accent });
        painter.text(caption, Align2::CENTER_CENTER, title, font.clone(), fg);
    }
}

pub(super) fn device_title_font(ui: &egui::Ui) -> egui::FontId {
    bold_font(ui, 12.5)
}
pub const PREFERENCES: [ThemePreference; 3] = [
    ThemePreference::Light,
    ThemePreference::Dark,
    ThemePreference::System,
];

// Keep storage local to the application. Enabling egui's serde feature merely
// for this field would unnecessarily change the shared SDK dependency graph.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "ThemePreference")]
pub enum PreferenceStorage {
    Dark,
    Light,
    System,
}

pub fn preference_label(preference: ThemePreference) -> &'static str {
    uu_i18n::text(match preference {
        ThemePreference::Light => "浅色",
        ThemePreference::Dark => "深色",
        ThemePreference::System => "跟随系统",
    })
}

pub fn color_theme_label(color: ColorTheme) -> &'static str {
    uu_i18n::text(match color {
        ColorTheme::Blue => "天蓝色",
        ColorTheme::LightBlue => "蓝",
        ColorTheme::SkyBlue => "天蓝色",
        ColorTheme::Animal => "动森",
    })
}

/// Keep the application choice independent of the current platform appearance.
/// egui resolves System from each platform ThemeChanged event; unsupported
/// platforms use the same light fallback as a fresh application configuration.
pub fn apply_preference(ctx: &egui::Context, preference: ThemePreference) {
    if update_preference(ctx, effective_preference(preference, current_color_theme(ctx))) { repaint_known_windows(ctx); }
}
/// Mode and color family are independent global application preferences.
/// Apply both before waking shared streaming/management viewports once.
pub fn apply_appearance(ctx: &egui::Context, preference: ThemePreference, color: ColorTheme) {
    let color_changed = apply_color_theme(ctx, color);
    let mode_changed = update_preference(ctx, effective_preference(preference, color));
    if color_changed || mode_changed { repaint_known_windows(ctx); }
}
fn effective_preference(preference: ThemePreference, color: ColorTheme) -> ThemePreference {
    if color.light_only() { ThemePreference::Light } else { preference }
}
fn update_preference(ctx: &egui::Context, preference: ThemePreference) -> bool {
    ctx.options_mut(|options| {
        let changed =
            options.theme_preference != preference || options.fallback_theme != egui::Theme::Light;
        options.theme_preference = preference;
        options.fallback_theme = egui::Theme::Light;
        changed
    })
}
fn repaint_known_windows(ctx: &egui::Context) {
    let viewports = ctx.input(|input| input.raw.viewports.keys().copied().collect::<Vec<_>>());
    for viewport in viewports { ctx.request_repaint_of(viewport); }
}

/// Appearance-only observer for standalone windows that do not own an App.
/// Its configuration always belongs to the current process/user; service data
/// and the identity whose permissions are being managed are not theme sources.
#[cfg(any(windows, test))]
#[derive(Default)]
pub struct PreferenceWatch {
    path: Option<std::path::PathBuf>,
    settings: super::settings::ApplicationWatch,
}
#[cfg(any(windows, test))]
impl PreferenceWatch {
    pub fn load_current(ctx: &egui::Context) -> Self {
        Self::for_path(ctx, super::settings::Settings::path())
    }
    fn for_path(ctx: &egui::Context, path: Option<std::path::PathBuf>) -> Self {
        let (preference, color) = path
            .as_deref()
            .and_then(|path| super::settings::Settings::load(path).ok())
            .map_or((DEFAULT_PREFERENCE, ColorTheme::default()), |settings| (settings.theme_preference, settings.color_theme));
        apply_appearance(ctx, preference, color);
        Self {
            path,
            settings: Default::default(),
        }
    }
    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(settings) = self
            .path
            .as_deref()
            .and_then(|path| self.settings.changed(path))
        {
            apply_appearance(ctx, settings.theme_preference, settings.color_theme);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sky_is_light_and_restores_the_saved_mode_when_changing_family() {
        let legacy:ColorTheme=serde_json::from_str("\"blue\"").unwrap();
        assert_eq!(legacy,ColorTheme::SkyBlue);
        assert!(!COLOR_THEMES.contains(&ColorTheme::Blue));
        let ctx=egui::Context::default();
        apply_appearance(&ctx,ThemePreference::Dark,legacy);
        assert_eq!(ctx.theme(),egui::Theme::Light);
        apply_appearance(&ctx,ThemePreference::Dark,ColorTheme::Animal);
        assert_eq!(ctx.theme(),egui::Theme::Dark);
        apply_appearance(&ctx,ThemePreference::System,ColorTheme::SkyBlue);
        let _=ctx.run(egui::RawInput{system_theme:Some(egui::Theme::Dark),..Default::default()},|ctx| {
            assert_eq!(ctx.theme(),egui::Theme::Light);
            assert_eq!(palette(&ctx.style().visuals).base,SKY_BLUE_LIGHT.base);
        });
    }

    #[test]
    fn system_follows_platform_events_and_explicit_choices_remain_fixed() {
        let ctx = egui::Context::default();
        apply_color_theme(&ctx, ColorTheme::Blue);
        apply_preference(&ctx, ThemePreference::System);
        for system in [egui::Theme::Dark, egui::Theme::Light, egui::Theme::Dark] {
            let _ = ctx.run(
                egui::RawInput {
                    system_theme: Some(system),
                    ..Default::default()
                },
                |ctx| {
                    assert_eq!(ctx.theme(), system);
                    assert_eq!(ctx.style().visuals.dark_mode, system == egui::Theme::Dark);
                    assert_eq!(
                        palette(&ctx.style().visuals).base,
                        if system == egui::Theme::Dark {
                            DARK.base
                        } else {
                            LIGHT.base
                        }
                    );
                    assert_eq!(ctx.style().spacing.interact_size.y, CONTROL_HEIGHT);
                },
            );
        }
        for preference in [ThemePreference::Light, ThemePreference::Dark] {
            apply_preference(&ctx, preference);
            for system in [egui::Theme::Light, egui::Theme::Dark] {
                let _ = ctx.run(
                    egui::RawInput {
                        system_theme: Some(system),
                        ..Default::default()
                    },
                    |ctx| {
                        assert_eq!(
                            ctx.theme(),
                            if preference == ThemePreference::Light {
                                egui::Theme::Light
                            } else {
                                egui::Theme::Dark
                            }
                        );
                    },
                );
            }
        }
    }

    #[test]
    fn system_mode_and_color_family_are_independent_for_each_context() {
        let cyan = egui::Context::default();
        let blue = egui::Context::default();
        apply(&cyan); apply(&blue);
        apply_appearance(&cyan, ThemePreference::System, ColorTheme::LightBlue);
        apply_appearance(&blue, ThemePreference::System, ColorTheme::Blue);
        for mode in [egui::Theme::Dark, egui::Theme::Light, egui::Theme::Dark] {
            let _ = cyan.run(egui::RawInput { system_theme:Some(mode), ..Default::default() }, |ctx| {
                assert_eq!(ctx.theme(), mode);
                assert_eq!(current_color_theme(ctx), ColorTheme::LightBlue);
                assert_eq!(palette(&ctx.style().visuals).accent, if mode==egui::Theme::Dark { LIGHT_BLUE_DARK.accent } else { LIGHT_BLUE_LIGHT.accent });
            });
            let _ = blue.run(egui::RawInput { system_theme:Some(mode), ..Default::default() }, |ctx| {
                assert_eq!(current_color_theme(ctx), ColorTheme::Blue);
                assert_eq!(palette(&ctx.style().visuals).accent, if mode==egui::Theme::Dark { DARK.accent } else { LIGHT.accent });
            });
        }
        apply_appearance(&cyan, ThemePreference::Light, ColorTheme::LightBlue);
        assert_eq!(cyan.theme(), egui::Theme::Light);
        assert_eq!(blue.options(|o| o.theme_preference), ThemePreference::System);
        assert_eq!(current_color_theme(&blue), ColorTheme::Blue);
    }

    #[test]
    fn light_default_and_unknown_system_share_the_light_palette() {
        let ctx = egui::Context::default();
        apply_color_theme(&ctx, ColorTheme::Blue);
        apply_preference(&ctx, DEFAULT_PREFERENCE);
        assert_eq!(ctx.theme(), egui::Theme::Light);
        apply_preference(&ctx, ThemePreference::System);
        let _ = ctx.run(Default::default(), |ctx| {
            assert_eq!(ctx.theme(), egui::Theme::Light);
            assert_eq!(palette(&ctx.style().visuals).base, LIGHT.base);
        });
        // Extensions register their shared styles without replacing the choice.
        apply(&ctx);
        assert_eq!(
            ctx.options(|options| options.theme_preference),
            ThemePreference::System
        );
    }

    #[test]
    fn changing_the_global_choice_wakes_each_known_window_once() {
        use std::sync::{Arc, Mutex};
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let child = egui::ViewportId::from_hash_of("theme-stream-window");
        for _ in 0..4 {
            let mut input = egui::RawInput::default();
            input.viewports.entry(child).or_default();
            let _ = ctx.run(input.clone(), |ctx| {
                ctx.show_viewport_deferred(child, Default::default(), |_, _| {})
            });
            input.viewport_id = child;
            let _ = ctx.run(input, |_| {});
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observed = calls.clone();
        ctx.set_request_repaint_callback(move |info| {
            observed.lock().unwrap().push(info.viewport_id)
        });
        let mut input = egui::RawInput::default();
        input.viewports.entry(child).or_default();
        let _ = ctx.run(input, |ctx| {
            ctx.show_viewport_deferred(child, Default::default(), |_, _| {});
            calls.lock().unwrap().clear();
            apply_preference(ctx, ThemePreference::Dark);
            let actual = calls.lock().unwrap().clone();
            assert_eq!(actual.len(), 2);
            assert!(actual.contains(&egui::ViewportId::ROOT));
            assert!(actual.contains(&child));
            calls.lock().unwrap().clear();
            apply_preference(ctx, ThemePreference::Dark);
            assert!(
                calls.lock().unwrap().is_empty(),
                "unchanged preferences must not poll native windows"
            );
        });
    }

    #[test]
    fn standalone_window_loads_and_observes_the_same_saved_theme() {
        let root =
            std::env::temp_dir().join(format!("eclipse-theme-watch-{}", uuid::Uuid::new_v4()));
        let path = root.join("gui-settings.yaml");
        let mut settings = super::super::settings::Settings::default();
        settings.theme_preference = ThemePreference::Dark;
        settings.color_theme = ColorTheme::LightBlue;
        settings.save(&path).unwrap();
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut watch = PreferenceWatch::for_path(&ctx, Some(path.clone()));
        assert_eq!(
            ctx.theme(),
            egui::Theme::Dark,
            "management windows load the saved choice before their first frame"
        );
        assert_eq!(current_color_theme(&ctx), ColorTheme::LightBlue);
        settings.theme_preference = ThemePreference::System;
        settings.color_theme = ColorTheme::Blue;
        settings.save(&path).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while ctx.options(|options| options.theme_preference) != ThemePreference::System || current_color_theme(&ctx) != ColorTheme::Blue {
            watch.poll(&ctx);
            assert!(
                std::time::Instant::now() < deadline,
                "global appearance update was not delivered"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = ctx.run(
            egui::RawInput {
                system_theme: Some(egui::Theme::Light),
                ..Default::default()
            },
            |ctx| {
                assert_eq!(ctx.theme(), egui::Theme::Light);
            },
        );
        drop(watch);
        std::fs::remove_dir_all(root).unwrap();
    }
}

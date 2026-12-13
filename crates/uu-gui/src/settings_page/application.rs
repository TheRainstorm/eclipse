//! Shared launcher and stream application settings.
use super::{group, note, Actions, Settings, SoftwareSection, WallpaperSource};
use crate::{theme, ui::Icon, wallpaper_plugins, workspace_ui::SettingsView};
use eframe::egui::{self, Color32, Stroke, Ui};

pub(crate) fn navigation(ctx: &egui::Context, view: &mut SettingsView) {
    use SettingsView::Software;
    use SoftwareSection::*;
    let items = [
        (Software(General), Icon::Settings, General.label()),
        (Software(Appearance), Icon::Picture, Appearance.label()),
        (Software(Shortcuts), Icon::Keyboard, Shortcuts.label()),
        (Software(Discovery), Icon::Globe, Discovery.label()),
        (
            SettingsView::Plugins,
            Icon::Extension,
            uu_i18n::text("插件管理"),
        ),
        (SettingsView::About, Icon::Info, uu_i18n::text("关于")),
    ];
    let p = theme::palette(&ctx.style().visuals);
    if ctx.screen_rect().width() < 780. {
        egui::TopBottomPanel::top("compact-settings-navigation")
            .frame(egui::Frame::none().fill(p.card).inner_margin(8.))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(2., 4.);
                    for (tab, _, title) in items {
                        let short = match tab {
                            Software(Discovery) => uu_i18n::text("发现"),
                            SettingsView::Plugins => uu_i18n::text("插件"),
                            _ => title,
                        };
                        if theme::selectable_tab(ui, *view == tab, short)
                            .on_hover_text(title)
                            .clicked()
                        {
                            *view = tab;
                        }
                    }
                });
            });
        return;
    }
    egui::SidePanel::left("home-settings-navigation")
        .exact_width(202.)
        .resizable(false)
        .frame(
            egui::Frame::none()
                .fill(p.card)
                .inner_margin(egui::Margin::symmetric(14., 22.)),
        )
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 6.;
            for (tab, icon, label) in items {
                if tab == SettingsView::About {
                    ui.separator();
                }
                if theme::menu_control(ui, label, Some(icon), false, false, "", *view == tab)
                    .clicked()
                {
                    *view = tab;
                }
            }
        });
}

pub(crate) fn software(
    ui: &mut Ui,
    s: &mut Settings,
    actions: &mut Actions,
    section: SoftwareSection,
    wallpapers: &[wallpaper_plugins::Available],
) {
    match section {
        SoftwareSection::Shortcuts => group(ui, uu_i18n::text("客户端快捷键"), |ui| {
            let mut bindings = s.application_hotkeys().clone();
            #[cfg(windows)]
            if !s.application_hotkeys().chords(uu_core::hotkeys::Action::SessionCenter).is_empty()
                && !crate::platform::session_center_global_registered()
                && !crate::shortcuts_ui::recording(ui.ctx())
            {
                note(ui, &uu_i18n::format!("{}（系统热键不可用）", uu_core::hotkeys::Action::SessionCenter.label()));
            }
            crate::shortcuts_ui::editor(ui, &mut bindings);
            if &bindings != s.application_hotkeys() {
                s.application_hotkeys = Some(bindings);
            }
            note(
                ui,
                uu_i18n::text(
                    "会话中心快捷键可展开或关闭面板。串流中使用时，操作仍由本机处理。",
                ),
            );
            note(ui,uu_i18n::text("快捷键属于本机应用，所有串流窗口共用；保存后会更新已打开的新版窗口。设备画质配置不覆盖快捷键。"));
        }),
        SoftwareSection::General => general(ui, s),
        SoftwareSection::Appearance => appearance(ui, s, actions, wallpapers),
        SoftwareSection::Discovery => group(ui, "", |ui| {
            theme::setting_switch(
                ui,
                &mut s.lan_discovery,
                uu_i18n::text("自动查找局域网设备"),
            );
            note(
                ui,
                uu_i18n::text(
                    "关闭后仍可使用保存的地址或手动添加设备；本机服务入口在连接服务中管理。",
                ),
            );
        }),
    }
}

// Keep controls on the right, without handing a right-to-left layout down to
// native popups, drag values or the slider itself.
fn row(ui: &mut Ui, label: &str, control_width: f32, controls: impl FnOnce(&mut Ui)) {
    let width = ui.available_width();
    let gap = ui.spacing().item_spacing.x;
    let label_width = width - control_width - gap;
    let required = ui
        .painter()
        .layout_no_wrap(
            label.into(),
            egui::TextStyle::Body.resolve(ui.style()),
            Color32::WHITE,
        )
        .size()
        .x;
    if label_width < required {
        ui.label(label);
        controls(ui);
        return;
    }
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(label_width, theme::CONTROL_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(label_width);
                ui.label(label);
            },
        );
        controls(ui);
    });
}

fn general(ui: &mut Ui, s: &mut Settings) {
    group(ui, "", |ui| {
        row(ui, uu_i18n::text("界面语言"), 188., |ui| {
            theme::Select::from_id_salt("application-language")
                .width(188.)
                .selected_text(s.language.label())
                .show_ui(ui, |ui| {
                    for language in uu_i18n::Language::ALL {
                        theme::selectable_value(ui, &mut s.language, language, language.label());
                    }
                });
        });
        ui.separator();
        theme::setting_switch(
            ui,
            &mut s.app_autostart,
            uu_i18n::text("登录系统时自动打开软件"),
        );
        ui.separator();
        theme::setting_switch(
            ui,
            s.start_service_on_open.get_or_insert(true),
            uu_i18n::text("打开软件时自动启动服务"),
        );
        note(
            ui,
            uu_i18n::text(
                "关闭后不会随软件自动启动或更新本机服务；已运行的服务继续运行，也可在服务管理中手动启停。",
            ),
        );
        if crate::tray::supported() {
            ui.separator();
            theme::setting_switch(
                ui,
                &mut s.close_to_tray,
                uu_i18n::text("关闭主窗口时最小化到系统托盘"),
            );
            note(
                ui,
                uu_i18n::text("共享服务继续运行；从托盘菜单重新打开或退出 Eclipse。"),
            );
        }
    });
}

pub(crate) fn tutorial_button(ui: &mut Ui, actions: &mut Actions) {
    if ui
        .add(theme::secondary_button(uu_i18n::text("打开新手教程")))
        .on_hover_text(uu_i18n::text("随时重看连接与配对说明。"))
        .clicked()
    {
        actions.tutorial = true;
    }
}

fn swatches(ui: &mut Ui, color: &mut theme::ColorTheme) {
    let p = theme::palette(ui.visuals());
    let mode = if ui.visuals().dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    ui.columns(theme::COLOR_THEMES.len(), |columns| {
        for (col, choice) in columns.iter_mut().zip(theme::COLOR_THEMES) {
            let label = theme::color_theme_label(choice);
            let width = col.available_width();
            let (rect, mut response) =
                col.allocate_exact_size(egui::vec2(width, 84.), egui::Sense::click());
            if response.clicked() && *color != choice {
                *color = choice;
                response.mark_changed();
            }
            let selected = *color == choice;
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::RadioButton,
                    col.is_enabled(),
                    selected,
                    label,
                )
            });
            let sample = theme::palette(&theme::visuals_with_color(mode, choice));
            let paint = col.painter();
            let outline = if selected || response.has_focus() {
                Stroke::new(2., p.primary)
            } else {
                Stroke::new(
                    1.,
                    if response.hovered() {
                        p.accent
                    } else {
                        p.border
                    },
                )
            };
            paint.rect(rect, 10., if selected { p.hover } else { p.card }, outline);
            let mut preview = rect.shrink(7.);
            preview.max.y -= 24.;
            paint.rect_filled(preview, 5., sample.sidebar);
            let content = preview.shrink(6.);
            let panel = egui::Rect::from_min_max(
                egui::pos2(content.left() + content.width() * 0.26, content.top()),
                content.right_bottom(),
            );
            paint.rect_filled(panel, 4., sample.card);
            for (i, width) in [0.56, 0.35].into_iter().enumerate() {
                let left = panel.left_top() + egui::vec2(7., 7. + i as f32 * 7.);
                paint.rect_filled(
                    egui::Rect::from_min_size(left, egui::vec2(panel.width() * width, 3.)),
                    2.,
                    sample.muted.gamma_multiply(0.65),
                );
            }
            let right = panel.right_bottom() - egui::vec2(6., 5.);
            paint.rect_filled(
                egui::Rect::from_min_max(right - egui::vec2(panel.width() * 0.30, 7.), right),
                3.,
                sample.primary,
            );
            let y = rect.bottom() - 16.;
            let center = egui::pos2(rect.center().x, y);
            paint.text(
                center,
                egui::Align2::CENTER_CENTER,
                label,
                egui::TextStyle::Button.resolve(col.style()),
                if selected { p.accent } else { p.text },
            );
            if selected {
                let check = rect.left_top() + egui::vec2(16., 16.);
                paint.circle_filled(check, 8., p.primary);
                paint.add(egui::Shape::line(
                    vec![
                        check + egui::vec2(-4., 0.),
                        check + egui::vec2(-1., 3.),
                        check + egui::vec2(4., -3.),
                    ],
                    Stroke::new(1.6, p.primary_text),
                ));
            }
            response.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
    });
}

fn appearance(
    ui: &mut Ui,
    s: &mut Settings,
    actions: &mut Actions,
    wallpapers: &[wallpaper_plugins::Available],
) {
    group(ui, uu_i18n::text("界面主题"), |ui| {
        swatches(ui, &mut s.color_theme);
        ui.add_space(4.);
        if s.color_theme.light_only() {
            note(ui, uu_i18n::text("天蓝色使用浅色外观。"));
        } else {
            row(ui, uu_i18n::text("明暗模式"), 190., |ui| {
                theme::Select::from_id_salt("application-theme")
                    .width(190.)
                    .selected_text(theme::preference_label(s.theme_preference))
                    .show_ui(ui, |ui| {
                        for preference in theme::PREFERENCES {
                            theme::selectable_value(
                                ui,
                                &mut s.theme_preference,
                                preference,
                                theme::preference_label(preference),
                            );
                        }
                    });
            });
        }
        note(ui, uu_i18n::text("保存后应用到主窗口和串流窗口。"));
    });
    group(ui, uu_i18n::text("设备页外观"), |ui| {
        for (label, value, limits) in [
            (
                "设备图标大小",
                &mut s.device_icon_size,
                crate::settings::DEVICE_ICON_RANGE,
            ),
            (
                "设备文字大小",
                &mut s.device_text_size,
                crate::settings::DEVICE_TEXT_RANGE,
            ),
        ] {
            let control = (ui.available_width() * 0.58).clamp(192., 380.);
            row(ui, uu_i18n::text(label), control, |ui| {
                ui.scope(|ui| {
                    ui.spacing_mut().slider_width =
                        (control - 82.).min((ui.available_width() - 82.).max(50.));
                    theme::slider(ui, egui::Slider::new(value, limits).suffix(" px"));
                });
            });
        }
        ui.separator();
        theme::setting_switch(ui, &mut s.wallpaper_enabled, uu_i18n::text("显示背景壁纸"));
        if !s.wallpaper_enabled {
            return;
        }
        row(ui, uu_i18n::text("壁纸图片来源"), 242., |ui| {
            let selected = if s.wallpaper_source == WallpaperSource::Plugin {
                wallpapers
                    .iter()
                    .find(|item| Some(&item.selection) == s.wallpaper_plugin.as_ref())
                    .map(|item| item.source.name.as_str())
                    .unwrap_or(uu_i18n::text("插件来源不可用"))
            } else {
                s.wallpaper_source.label()
            };
            theme::Select::from_id_salt("wallpaper-source")
                .width(242.)
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for source in WallpaperSource::ALL {
                        theme::selectable_value(
                            ui,
                            &mut s.wallpaper_source,
                            source,
                            source.label(),
                        );
                    }
                    for item in wallpapers {
                        if theme::selectable_label(
                            ui,
                            s.wallpaper_source == WallpaperSource::Plugin
                                && Some(&item.selection) == s.wallpaper_plugin.as_ref(),
                            &item.source.name,
                        )
                        .clicked()
                        {
                            s.wallpaper_source = WallpaperSource::Plugin;
                            s.wallpaper_plugin = Some(item.selection.clone());
                        }
                    }
                });
        });
        row(ui, uu_i18n::text("壁纸刷新策略"), 242., |ui| {
            theme::Select::from_id_salt("wallpaper-refresh")
                .width(150.)
                .selected_text(s.wallpaper_refresh.label())
                .show_ui(ui, |ui| {
                    for policy in crate::settings::WallpaperRefresh::ALL {
                        theme::selectable_value(
                            ui,
                            &mut s.wallpaper_refresh,
                            policy,
                            policy.label(),
                        );
                    }
                });
            if s.wallpaper_refresh == crate::settings::WallpaperRefresh::EveryHours {
                theme::number_input(
                    ui,
                    egui::DragValue::new(&mut s.wallpaper_refresh_hours)
                        .range(1..=8760)
                        .suffix(uu_i18n::text(" 小时")),
                );
            }
        });
        if s.wallpaper_source == WallpaperSource::Plugin {
            note(
                ui,
                uu_i18n::text("壁纸来源及筛选条件由已启用的插件提供，可在插件设置中调整。"),
            );
        }
        if s.wallpaper_source == WallpaperSource::CustomApi {
            ui.label(uu_i18n::text("壁纸图片接口"));
            ui.add(
                theme::Input::new(&mut s.wallpaper_api)
                    .desired_width(f32::INFINITY)
                    .hint_text("https://example.com/image"),
            );
        }
        note(ui,uu_i18n::text("摄影使用 Lorem Picsum；更多来源由插件提供。自定义 API 可填写图片地址，首次显示缓存后再按策略刷新；失败保留已有壁纸，收藏按顺序轮换。"));
        ui.horizontal_wrapped(|ui| {
            if ui
                .add(theme::secondary_button(uu_i18n::text("上一张壁纸")))
                .clicked()
            {
                actions.previous_wallpaper = true;
            }
            if ui
                .add(theme::secondary_button(uu_i18n::text("下一张壁纸")))
                .clicked()
            {
                actions.next_wallpaper = true;
            }
            if s.wallpaper_source == WallpaperSource::Bing
                && ui
                    .add(theme::secondary_button(uu_i18n::text("返回今日壁纸")))
                    .clicked()
            {
                actions.today_wallpaper = true;
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn choosing_a_swatch_only_changes_the_draft() {
        let ctx = egui::Context::default();
        theme::apply_color_theme(&ctx, theme::ColorTheme::SkyBlue);
        let mut draft = theme::ColorTheme::SkyBlue;
        for pressed in [None, Some(true), Some(false)] {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(560., 250.),
                )),
                ..Default::default()
            };
            if let Some(pressed) = pressed {
                let pos = egui::pos2(280., 44.);
                input.events = vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| swatches(ui, &mut draft));
            });
        }
        assert_eq!(draft, theme::ColorTheme::LightBlue);
        assert_eq!(theme::current_color_theme(&ctx), theme::ColorTheme::SkyBlue);
    }
}

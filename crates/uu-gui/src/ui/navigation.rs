//! Launcher navigation and the native window drag region.
use super::{icon, icon_button_tinted, icon_menu, logo, Icon};
use crate::{
    theme,
    workspace_ui::{Page, SettingsView},
    App,
};
use eframe::egui::{self, Color32, Rect, Response, Sense, Stroke, Vec2};

const GAP: f32 = 3.;
const DRAG_SPACE: f32 = 36.;
const ICON_SLOT: f32 = 38.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Full,
    Short,
    Icons,
}

struct Destination {
    label: &'static str,
    short: &'static str,
    icon: Icon,
    selected: bool,
    status: Option<Color32>,
}

impl Destination {
    fn label(&self, mode: Mode) -> &'static str {
        match mode {
            Mode::Full => self.label,
            Mode::Short => self.short,
            Mode::Icons => "",
        }
    }

    fn width(&self, ui: &egui::Ui, mode: Mode) -> f32 {
        if mode == Mode::Icons {
            return ICON_SLOT;
        }
        let width = ui
            .painter()
            .layout_no_wrap(
                self.label(mode).into(),
                egui::TextStyle::Button.resolve(ui.style()),
                Color32::WHITE,
            )
            .size()
            .x;
        width.ceil() + if mode == Mode::Full { 48. } else { 20. }
    }

    fn show(&self, ui: &mut egui::Ui, mode: Mode) -> Response {
        let size = egui::vec2(self.width(ui, mode), 36.);
        let response = ui.add(theme::ghost_button("").min_size(size).selected(self.selected));
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::SelectableLabel,
                ui.is_enabled(),
                self.selected,
                self.label,
            )
        });
        let p = theme::palette(ui.visuals());
        let ink = if self.selected { p.accent } else { p.text };
        let rect = response.rect;
        if mode != Mode::Short {
            let center = if mode == Mode::Icons {
                rect.center()
            } else {
                rect.left_center() + egui::vec2(20., 0.)
            };
            icon(
                ui.painter(),
                Rect::from_center_size(center, Vec2::splat(18.)),
                self.icon,
                ink,
            );
        }
        if mode != Mode::Icons {
            let center = rect.center() + egui::vec2(if mode == Mode::Full { 13. } else { 0. }, 0.);
            ui.painter().text(
                center,
                egui::Align2::CENTER_CENTER,
                self.label(mode),
                egui::TextStyle::Button.resolve(ui.style()),
                ink,
            );
        }
        if let Some(color) = self.status {
            let center = if mode == Mode::Full {
                rect.left_center() + egui::vec2(28., 6.)
            } else {
                rect.right_top() + egui::vec2(-7., 7.)
            };
            ui.painter().circle(center, 4., color, Stroke::new(1.5, p.card));
        }
        response.on_hover_text(self.label)
    }
}

fn layout(ui: &egui::Ui, destinations: &[Destination], available: f32, brand_width: f32) -> (Mode, bool) {
    let width = |mode| {
        destinations
            .iter()
            .map(|item| item.width(ui, mode) + GAP)
            .sum::<f32>()
    };
    for mode in [Mode::Full, Mode::Short, Mode::Icons] {
        let remaining = available - width(mode) - DRAG_SPACE;
        if remaining >= brand_width {
            return (mode, true);
        }
        if mode == Mode::Short && remaining >= 42. {
            return (mode, false);
        }
    }
    (Mode::Icons, false)
}

fn drag(ui: &mut egui::Ui, width: f32) -> Response {
    let (_, response) = ui.allocate_exact_size(
        egui::vec2(width.max(0.), theme::TOOLBAR_HEIGHT),
        Sense::click_and_drag(),
    );
    if response.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    response
}

impl App {
    pub(super) fn title_bar(&mut self, ctx: &egui::Context) {
        let page = self.workspace.route.page;
        #[cfg(windows)]
        let running = self.workspace.background_service.online();
        #[cfg(not(windows))]
        let running = self.workspace.host.running();
        let failed = self
            .workspace
            .host
            .statuses()
            .iter()
            .any(|(_, status)| matches!(status, uu_core::device_internet::EndpointStatus::Error(_)));
        let plugins = self.plugins.pages(uu_plugin_sdk::Placement::Navigation);
        let update = self
            .software_updates
            .version()
            .map(|tag| uu_i18n::format!("有新版本 {}", tag));
        let p = theme::palette(&ctx.style().visuals);
        let status = if failed {
            p.danger
        } else if running {
            p.success
        } else {
            p.muted
        };
        let items = [
            Destination {
                label: uu_i18n::text("设备列表"),
                short: uu_i18n::text("设备"),
                icon: Icon::Desktop,
                selected: page == Page::Devices,
                status: None,
            },
            Destination {
                label: uu_i18n::text("会话中心"),
                short: uu_i18n::text("会话"),
                icon: Icon::Person,
                selected: false,
                status: None,
            },
            Destination {
                label: uu_i18n::text("服务管理"),
                short: uu_i18n::text("服务"),
                icon: Icon::Globe,
                selected: page == Page::Services,
                status: Some(status),
            },
            Destination {
                label: uu_i18n::text("应用设置"),
                short: uu_i18n::text("设置"),
                icon: Icon::Settings,
                selected: page == Page::Settings,
                status: None,
            },
        ];
        egui::TopBottomPanel::top("home-title")
            .exact_height(62.)
            .frame(
                egui::Frame::none()
                    .fill(p.card)
                    .inner_margin(egui::Margin::symmetric(14., 10.)),
            )
            .show(ctx, |ui| {
                let bar = ui.max_rect().expand2(egui::vec2(14., 10.));
                if page == Page::Devices
                    && self.preferences.wallpaper_enabled
                    && matches!(self.workspace.route.device, crate::workspace_ui::DeviceView::List)
                {
                    self.background.paint_title_material(ui, bar);
                }
                ui.painter()
                    .hline(bar.x_range(), bar.bottom() - 0.5, Stroke::new(1., p.border));
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    let font = theme::bold_font(ui, 20.);
                    let brand = ui
                        .painter()
                        .layout_no_wrap(crate::brand::NAME.into(), font, p.text);
                    let brand_width = 58. + brand.size().x;
                    let windows = 3 + usize::from(update.is_some()) + usize::from(!plugins.is_empty());
                    let right = windows as f32 * (theme::TOOLBAR_HEIGHT + GAP) + 12.;
                    let (mode, wordmark) = layout(ui, &items, ui.available_width() - right, brand_width);
                    let home = drag(ui, if wordmark { brand_width } else { 42. });
                    let center = home.rect.left_center() + egui::vec2(18., 0.);
                    logo(ui.painter(), Rect::from_center_size(center, Vec2::splat(32.)));
                    if wordmark {
                        ui.painter().galley(
                            home.rect.left_center() + egui::vec2(40., -brand.size().y / 2.),
                            brand,
                            p.text,
                        );
                    }
                    if home
                        .on_hover_text(crate::build_info::version_tooltip(&self.build_label))
                        .clicked()
                    {
                        self.select_workspace_page(Page::Devices);
                    }
                    if items[0].show(ui, mode).clicked() {
                        self.select_workspace_page(Page::Devices);
                    }
                    if items[1]
                        .show(ui, mode)
                        .on_hover_text(self.session_center_hint(running))
                        .clicked()
                    {
                        self.host_sessions.open();
                    }
                    let service = if failed {
                        "服务管理 · 部分入口异常"
                    } else if running {
                        "服务管理 · 运行中"
                    } else {
                        "服务管理 · 已停止"
                    };
                    if items[2]
                        .show(ui, mode)
                        .on_hover_text(uu_i18n::text(service))
                        .clicked()
                    {
                        self.select_workspace_page(Page::Services);
                    }
                    if items[3].show(ui, mode).clicked() {
                        self.select_workspace_page(Page::Settings);
                    }
                    if drag(ui, ui.available_width() - right).double_clicked() {
                        self.toggle_maximized(ctx);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button_tinted(ui, Icon::Close, uu_i18n::text("关闭"), false, p.muted)
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if icon_button_tinted(ui, Icon::Max, uu_i18n::text("最大化 / 还原"), false, p.muted)
                            .clicked()
                        {
                            self.toggle_maximized(ctx);
                        }
                        if icon_button_tinted(ui, Icon::Min, uu_i18n::text("最小化"), false, p.muted)
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        let (divider, _) = ui.allocate_exact_size(egui::vec2(6., 20.), Sense::hover());
                        ui.painter()
                            .vline(divider.center().x, divider.y_range(), Stroke::new(1., p.border));
                        if let Some(update) = update {
                            if icon_button_tinted(ui, Icon::Refresh, &update, false, p.accent).clicked() {
                                self.select_workspace_page(Page::Settings);
                                self.workspace.route.settings = SettingsView::About;
                            }
                        }
                        self.plugin_navigation(ui, plugins);
                    });
                });
            });
    }

    fn session_center_hint(&self, running: bool) -> String {
        let shortcut = self
            .preferences
            .hotkeys
            .label(uu_core::hotkeys::Action::SessionCenter);
        #[cfg(windows)]
        let shortcut = if !self
            .preferences
            .hotkeys
            .chords(uu_core::hotkeys::Action::SessionCenter)
            .is_empty()
            && !crate::platform::session_center_global_registered()
        {
            uu_i18n::format!("{}（系统热键不可用）", shortcut)
        } else {
            shortcut
        };
        format!(
            "{} · {}{}",
            uu_i18n::text("显示悬浮会话中心"),
            shortcut,
            if running || self.workspace.host.running() {
                ""
            } else {
                uu_i18n::text(" · 本机服务未运行")
            }
        )
    }

    fn plugin_navigation(&mut self, ui: &mut egui::Ui, mut pages: Vec<(String, uu_plugin_sdk::Page)>) {
        let selected = self.workspace.route.page == Page::Plugin;
        if pages.len() == 1 {
            let (id, page) = pages.remove(0);
            let color = theme::palette(ui.visuals()).text;
            if icon_button_tinted(
                ui,
                page.icon.unwrap_or(Icon::Extension),
                &page.title,
                selected,
                color,
            )
            .clicked()
            {
                self.select_plugin_page(id, page.id);
            }
        } else if !pages.is_empty() {
            icon_menu(ui, Icon::Extension, uu_i18n::text("插件页面"), |ui| {
                theme::compact_menu_style(ui);
                ui.set_width(220.);
                for (id, page) in pages {
                    let active = selected
                        && self
                            .workspace
                            .route
                            .plugin
                            .as_ref()
                            .is_some_and(|(p, sub)| p == &id && sub == &page.id);
                    if theme::menu_control(
                        ui,
                        page.title,
                        page.icon.or(Some(Icon::Extension)),
                        false,
                        false,
                        "",
                        active,
                    )
                    .clicked()
                    {
                        self.select_plugin_page(id, page.id);
                        ui.close_menu();
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_labels_take_priority_over_the_wordmark_and_leave_a_drag_region() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let items = [
                    ("Devices", "Devices"),
                    ("Session center", "Sessions"),
                    ("Service management", "Services"),
                    ("Application settings", "Settings"),
                ]
                .map(|(label, short)| Destination {
                    label,
                    short,
                    icon: Icon::Desktop,
                    selected: false,
                    status: None,
                });
                let reserved = 28. + 3. * (theme::TOOLBAR_HEIGHT + GAP) + 12.;
                assert_eq!(layout(ui, &items, 1100. - reserved, 124.), (Mode::Full, true));
                let available = 560. - reserved;
                let (mode, wordmark) = layout(ui, &items, available, 124.);
                assert_eq!(mode, Mode::Short);
                let used = items.iter().map(|item| item.width(ui, mode) + GAP).sum::<f32>();
                let logo = if wordmark { 124. } else { 42. };
                assert!(available - logo - used >= DRAG_SPACE);
                assert_eq!(layout(ui, &items, 248., 124.), (Mode::Icons, false));
            });
        });
    }
}

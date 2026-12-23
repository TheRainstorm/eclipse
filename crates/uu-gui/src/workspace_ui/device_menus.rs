//! Device actions and library actions have separate menus and share saved state.
use super::{compact_context_menu, muted, theme, Action, ClientEditorScope, DeviceView, Info, NamedClientSettings, Profile, Route, Workspace, COMPACT_CONTEXT_MENU_WIDTH};
use eframe::egui;
use uu_core::device_book::{ClientPresetChoice, Destination, LaunchConfig};
use uu_core::internet::PathPolicy;

#[derive(Default)]
pub(super) struct State {
    configs: Option<ConfigManager>,
    remove: Option<String>,
    error: String,
    context: Option<ContextMenu>,
}

#[derive(Clone)]
enum ConfigManager { Device(String), Global }

impl State {
    pub(super) fn open_global_configs(&mut self) { self.configs = Some(ConfigManager::Global); }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MenuPage { Routes, Configs }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side { Right, Left }

struct ContextMenu {
    owner: egui::Id,
    anchor: egui::Pos2,
    root: Option<egui::Rect>,
    flyout: Option<(MenuPage, egui::Rect)>,
    page: Option<MenuPage>,
}

fn side(root: egui::Rect, screen: egui::Rect, extent: f32) -> Option<Side> {
    if screen.right() - root.right() >= extent { Some(Side::Right) }
    else if root.left() - screen.left() >= extent { Some(Side::Left) }
    else { None }
}

#[test]
fn submenu_prefers_right_then_left_and_only_falls_back_when_neither_fits() {
    let root = egui::Rect::from_min_size(egui::pos2(275., 40.), egui::vec2(200., 140.));
    let screen = |left, right| egui::Rect::from_min_max(egui::pos2(left, 0.), egui::pos2(right, 480.));
    assert_eq!(side(root, screen(0., 800.), 205.), Some(Side::Right));
    assert_eq!(side(root, screen(0., 600.), 205.), Some(Side::Left));
    assert_eq!(side(root, screen(100., 600.), 205.), None);
}

// Own both panels as one context menu. egui 0.29's built-in submenu only
// anchors on the right and lets screen clamping move it over the main menu.
fn panel<R>(ctx: &egui::Context, id: egui::Id, anchor: egui::Pos2, pivot: egui::Align2,
    add_contents: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    let frame = egui::Frame::menu(&ctx.style());
    egui::Area::new(id).kind(egui::UiKind::Menu).order(egui::Order::Foreground)
        .fixed_pos(anchor).pivot(pivot)
        .default_width(COMPACT_CONTEXT_MENU_WIDTH + frame.total_margin().sum().x)
        .sense(egui::Sense::hover()).show(ctx, |ui| {
            frame.show(ui, |ui| {
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), add_contents).inner
            }).inner
        })
}

impl Workspace {
    pub(super) fn library_menu(&mut self, ui: &mut egui::Ui, info: &Info, actions: &mut Vec<Action>) {
        compact_context_menu(ui);
        if theme::menu_action(ui, true, uu_i18n::text("添加设备…")).clicked() {
            self.new_device(None, None); ui.close_menu();
        }
        ui.add_enabled_ui(!info.nearby.is_empty(), |ui| {
            ui.menu_button(uu_i18n::text("添加附近设备"), |ui| {
                for (name, address) in &info.nearby {
                    if theme::menu_action(ui, true, name).on_hover_text(address).clicked() {
                        if let Some(store) = &self.store {
                            if let Err(error) = store.upsert_device(name, Destination::Ip { address: address.clone(), legacy_device: None }, None) {
                                self.feedback.error(super::super::ui_feedback::Scope::Devices, uu_i18n::format!("无法添加设备：{error:#}"));
                            }
                            self.refresh();
                        }
                        ui.close_menu();
                    }
                }
            });
        });
        ui.separator();
        if theme::menu_action(ui, true, uu_i18n::text("刷新全部在线状态")).clicked() {
            self.presence.refresh(); ui.close_menu();
        }
        self.device_management_menu(ui, actions);
        ui.separator();
        ui.menu_button(uu_i18n::text("壁纸"), |ui| {
            if theme::menu_action(ui, info.wallpaper_ready, uu_i18n::text("收藏当前壁纸")).clicked() {
                actions.push(Action::FavoriteWallpaper); ui.close_menu();
            }
            if theme::menu_action(ui, info.wallpaper_download_ready, uu_i18n::text("下载当前壁纸…")).clicked() {
                actions.push(Action::DownloadWallpaper); ui.close_menu();
            }
            ui.separator();
            if theme::menu_action_hint(ui,info.wallpaper_previous,uu_i18n::text("上一张壁纸"),"F6").clicked(){actions.push(Action::PreviousWallpaper);ui.close_menu();}
            if theme::menu_action_hint(ui,info.wallpaper_next,uu_i18n::text("下一张壁纸"),"F5").clicked(){actions.push(Action::NextWallpaper);ui.close_menu();}
            if info.wallpaper_bing && theme::menu_action(ui,info.wallpaper_enabled,uu_i18n::text("返回今日壁纸")).clicked(){actions.push(Action::TodayWallpaper);ui.close_menu();}
            if let Some((width, height)) = info.wallpaper_size {
                ui.separator();
                ui.weak(uu_i18n::format!("原图：{} × {} 像素", width, height));
            }
        });
        ui.separator();
        if theme::menu_action(ui,true,uu_i18n::text("串流统计…")).clicked(){self.statistics.open=true;ui.close_menu();}
        if theme::menu_action(ui, true, uu_i18n::text("本机串流测试")).on_hover_text(uu_i18n::text("只读采集本机画面，通过本机回环完成编解码和显示；无需开启共享服务。")).clicked() {
            actions.push(Action::SelfStream); ui.close_menu();
        }
    }

    pub(super) fn device_context_menu(&mut self, response: &egui::Response, more: Option<&egui::Response>, profile: &Profile, actions: &mut Vec<Action>) {
        let ctx = &response.ctx;
        let owner = response.id;
        let trigger = more.filter(|button| button.clicked() || button.secondary_clicked());
        if response.secondary_clicked() || trigger.is_some() {
            let anchor = trigger.map(|button| button.rect.left_bottom())
                .or_else(|| response.interact_pointer_pos()).unwrap_or_else(|| response.rect.center());
            self.menus.context = Some(ContextMenu { owner, anchor, root: None, flyout: None, page: None });
            ctx.request_repaint();
        }
        if !self.menus.context.as_ref().is_some_and(|menu| menu.owner == owner) { return; }
        let mut menu = self.menus.context.take().unwrap();
        let (pointer, dismiss) = ctx.input(|input| {
            let pointer = &input.pointer;
            let outside = pointer.any_pressed() && pointer.interact_pos().is_some_and(|point| {
                menu.root.is_some_and(|rect| !rect.contains(point)) &&
                    !menu.flyout.is_some_and(|(_, rect)| rect.contains(point))
            });
            (pointer.clone(), outside || input.key_pressed(egui::Key::Escape) ||
                input.events.iter().any(|event| matches!(event, egui::Event::WindowFocused(false))))
        });
        if dismiss { ctx.request_repaint(); return; }

        let routes: Vec<_> = profile.routes.iter().filter(|route| self.route_visible(route)).collect();
        let connectable = routes.iter().any(|route| route.id == profile.selected_route);
        let screen = ctx.screen_rect();
        let gap = ctx.style().spacing.menu_spacing.max(0.);
        let width = COMPACT_CONTEXT_MENU_WIDTH + egui::Frame::menu(&ctx.style()).total_margin().sum().x;
        let mut close = false;
        let root = panel(ctx, owner.with("device-context"), menu.anchor, egui::Align2::LEFT_TOP, |ui| {
            let placement = menu.root.and_then(|rect| side(rect, screen, width + gap));
            if let Some(page) = menu.page {
                compact_context_menu(ui);
                if theme::menu_action(ui, true, format!("‹ {}", uu_i18n::text("返回"))).clicked() {
                    menu.page = None;
                    ctx.request_repaint();
                }
                ui.separator();
                self.device_menu_options(ui, profile, page, &routes, connectable, actions, &mut close);
                None
            } else {
                Some(self.device_menu_rows(ui, profile, !routes.is_empty(), connectable, placement, actions, &mut close))
            }
        });
        let root_rect = root.response.rect;
        let placement = side(root_rect, screen, width + gap);
        if menu.root.and_then(|rect| side(rect, screen, width + gap)) != placement { ctx.request_repaint(); }
        menu.root = Some(root_rect);
        if let Some(rows) = root.inner.filter(|_| !close) {
            if let Some(placement) = placement {
                // Keep the open pane while moving diagonally through the short gap.
                // Clicking a different row still switches immediately.
                let heading_to_child = menu.flyout.is_some_and(|(_, rect)| {
                    !pointer.is_still() && pointer.hover_pos().is_some_and(|pos|
                        rect.intersects_ray(pos, pointer.direction().normalized()))
                });
                let hovered = rows.iter().find(|(_, row)| row.enabled() && (row.clicked() || (row.hovered() && !heading_to_child)));
                let selected = hovered.map(|(page, _)| *page).or_else(|| {
                    menu.flyout.filter(|(_, rect)| heading_to_child || pointer.hover_pos().is_none_or(|pos|
                        rect.contains(pos) || !root_rect.contains(pos))).map(|(page, _)| page)
                });
                menu.flyout = selected.map(|page| {
                    let row = &rows.iter().find(|(item, _)| *item == page).unwrap().1;
                    let y = row.rect.top() - egui::Frame::menu(&ctx.style()).total_margin().top;
                    let (x, pivot) = match placement {
                        Side::Right => (root_rect.right() + gap, egui::Align2::LEFT_TOP),
                        Side::Left => (root_rect.left() - gap, egui::Align2::RIGHT_TOP),
                    };
                    let child = panel(ctx, owner.with("device-options"), egui::pos2(x, y), pivot, |ui|
                        self.device_menu_options(ui, profile, page, &routes, connectable, actions, &mut close));
                    ctx.set_sublayer(root.response.layer_id, child.response.layer_id);
                    (page, child.response.rect)
                });
            } else {
                menu.flyout = None;
                if let Some((page, _)) = rows.iter().find(|(_, row)| row.clicked()) {
                    menu.page = Some(*page);
                    ctx.request_repaint();
                }
            }
        } else { menu.flyout = None; }
        if close { ctx.request_repaint(); }
        else { self.menus.context = Some(menu); }
    }

    fn device_menu_rows(&mut self, ui: &mut egui::Ui, profile: &Profile, has_routes: bool,
        connectable: bool, placement: Option<Side>, actions: &mut Vec<Action>, close: &mut bool)
        -> [(MenuPage, egui::Response); 2] {
        compact_context_menu(ui);
        use uu_plugin_sdk::ui::Icon;
        let command = |ui: &mut egui::Ui, enabled, label, icon| {
            theme::menu_command(ui, enabled, uu_i18n::text(label), icon, None)
        };
        if command(ui, connectable, "连接此设备", Icon::Play).clicked() {
            actions.push(Action::Open(profile.id.clone(), LaunchConfig::Selected)); *close = true;
        }
        if cfg!(windows) && profile.route().is_ok_and(|route| crate::sessions::supports_clone(&route.destination))
            && command(ui, connectable, "克隆远端多屏幕", Icon::Desktop)
                .on_hover_text(crate::stream_tabs_ui::clone_displays_hint()).clicked() {
            actions.push(Action::CloneLocalDisplays(profile.id.clone()));
            *close = true;
        }
        let edge = Some(if placement == Some(Side::Left) { egui::Align::LEFT } else { egui::Align::RIGHT });
        let routes = theme::menu_command(ui, has_routes, uu_i18n::text("连接方式"), Icon::Globe, edge);
        let configs = theme::menu_command(ui, true, uu_i18n::text("串流配置"), Icon::Settings, edge);
        ui.separator();
        if command(ui, true, "刷新在线状态", Icon::Refresh).clicked() {
            self.presence.refresh(); *close = true;
        }
        if command(ui, true, "设备详情…", Icon::Info).clicked() {
            self.route.device = DeviceView::Details(profile.id.clone()); *close = true;
        }
        ui.separator();
        let remove = ui.scope(|ui| {
            ui.visuals_mut().override_text_color = Some(theme::palette(ui.visuals()).danger);
            command(ui, self.store.is_some(), "移除此设备…", Icon::Trash)
        });
        if remove.inner.clicked() {
            self.confirm_device_removal(profile); *close = true;
        }
        [(MenuPage::Routes, routes), (MenuPage::Configs, configs)]
    }

    fn device_menu_options(&mut self, ui: &mut egui::Ui, profile: &Profile, page: MenuPage,
        routes: &[&Route], connectable: bool, actions: &mut Vec<Action>, close: &mut bool) {
        compact_context_menu(ui);
        // Area remembers its last size. Switching from one short route to a
        // longer list of presets must allow the pane to grow on this frame.
        ui.set_max_height(ui.ctx().screen_rect().height() * 0.65);
        egui::ScrollArea::vertical()
            .id_salt(("device-options", page))
            .show(ui, |ui| match page {
                MenuPage::Routes => self.route_options(ui, profile, routes, close),
                MenuPage::Configs => self.config_options(ui, profile, connectable, actions, close),
            });
    }

    fn route_options(&mut self, ui: &mut egui::Ui, profile: &Profile, routes: &[&Route], close: &mut bool) {
        compact_context_menu(ui);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        for route in routes {
            let label = self.route_label(route);
            if theme::selectable_label(ui, profile.selected_route == route.id, &label).on_hover_text(label).clicked() {
                if let Some(store) = &self.store {
                    if let Err(error) = store.select_route(&profile.id, &route.id) {
                        self.feedback.error(self.device_scope(), uu_i18n::format!("无法保存连接方式：{e:#}", e=error));
                    }
                }
                self.refresh(); *close = true;
            }
        }
        if let Ok(route) = profile.route() {
            if matches!(&route.destination, Destination::Vps { .. }) {
                ui.separator();
                ui.weak(uu_i18n::text("媒体路径 · 下次连接生效"));
                for (path, label, help) in [
                    (PathPolicy::Automatic, "自动（直连优先）", "优先尝试 P2P，直连不可用时走 TURN 中转。"),
                    (PathPolicy::DirectOnly, "强制直连", "只使用 P2P，直连失败时结束本次连接。"),
                    (PathPolicy::RelayOnly, "强制中转", "使用 TURN 中转，需要服务器提供中转配置。"),
                ] {
                    if theme::selectable_label(ui, route.turn_path == path, uu_i18n::text(label))
                        .on_hover_text(uu_i18n::text(help)).clicked()
                    {
                        if path != route.turn_path {
                            if let Some(store) = &self.store {
                                if let Err(error) = store.select_turn_path(&profile.id, &route.id, path) {
                                    self.feedback.error(self.device_scope(), uu_i18n::format!("无法保存媒体路径：{error:#}"));
                                }
                            }
                            self.refresh();
                        }
                        *close = true;
                    }
                }
            }
        }
    }

    fn config_options(&mut self, ui: &mut egui::Ui, profile: &Profile, connectable: bool, actions: &mut Vec<Action>, close: &mut bool) {
        compact_context_menu(ui);
        let current = self.client_preset_choice(profile);
        let globals = self.global_client_presets().to_vec();
        let mut render_rows = |this: &mut Self, ui: &mut egui::Ui, rows: Vec<(ClientPresetChoice, &str)>| {
            for (choice, name) in rows {
                let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
                let (select, start) = ui.push_id(&choice, |ui| {
                    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let button = theme::secondary_button(uu_i18n::text("串流")).small();
                        let start = ui.add_enabled(connectable, button).clicked();
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        let select = theme::selectable_label(ui, current == choice, name).on_hover_text(name).clicked();
                        (select, start)
                    }).inner
                }).inner;
                if start {
                    actions.push(Action::Open(profile.id.clone(), choice.into()));
                    *close = true;
                } else if select {
                    this.select_client_preset(&profile.id, choice);
                    *close = true;
                }
            }
        };
        ui.weak(uu_i18n::text("全局配置"));
        render_rows(self, ui, std::iter::once((ClientPresetChoice::Default, uu_i18n::text("默认配置")))
            .chain(globals.iter().map(|value| (ClientPresetChoice::Global(value.id.clone()), value.name.as_str()))).collect());
        if !profile.client_configs.is_empty() {
            ui.separator();
            ui.weak(uu_i18n::text("设备专用配置"));
            render_rows(self, ui, profile.client_configs.iter().map(|value| (ClientPresetChoice::Device(value.id.clone()), value.name.as_str())).collect());
        }
        ui.separator();
        if theme::menu_action(ui, true, uu_i18n::text("编辑当前配置…")).clicked() {
            self.edit_selected_client_config(profile); *close = true;
        }
        if theme::menu_action(ui, true, uu_i18n::text("新建配置…")).clicked() {
            self.edit_client_config(profile, None, false); *close = true;
        }
        if theme::menu_action(ui, self.shared_presets.is_ok(), uu_i18n::text("新建全局配置…")).clicked() {
            self.edit_named_client_config(ClientEditorScope::Global, None, false); *close = true;
        }
        if theme::menu_action(ui, true, uu_i18n::text("管理配置…")).clicked() {
            self.menus.configs = Some(ConfigManager::Device(profile.id.clone())); *close = true;
        }
    }


    pub(super) fn edit_selected_client_config(&mut self, profile: &Profile) {
        match self.client_preset_choice(profile) {
            ClientPresetChoice::Default => self.edit_global_client_config(),
            ClientPresetChoice::Global(id) => {
                if let Some(value) = self.global_client_presets().iter().find(|v| v.id == id).cloned() {
                    self.edit_named_client_config(ClientEditorScope::Global, Some(value), false);
                }
            }
            ClientPresetChoice::Device(id) => {
                if let Some(value) = profile.client_configs.iter().find(|v| v.id == id).cloned() {
                    self.edit_client_config(profile, Some(value), false);
                }
            }
        }
    }

    pub(super) fn device_config_summary(&mut self, ui: &mut egui::Ui, profile: &Profile) {
        ui.horizontal(|ui| {
            theme::section_title(ui, uu_i18n::text("串流配置"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme::secondary_button(uu_i18n::text("管理配置…")).small()).clicked() {
                    self.menus.configs = Some(ConfigManager::Device(profile.id.clone()));
                }
            });
        });
        ui.add_space(4.);
        self.client_config_picker(ui, profile);
        muted(ui, uu_i18n::text("修改配置只影响下次连接。"));
    }

    fn client_config_list(&mut self, ui: &mut egui::Ui, profile: &Profile) {
        ui.strong(uu_i18n::text("串流配置"));
        ui.add_space(8.);
        self.client_config_picker(ui, profile);
        muted(ui, uu_i18n::text("修改配置只影响下次连接。"));
        ui.add_space(6.);
        ui.separator();
        let device_scope = ClientEditorScope::Device(profile.id.clone());
        self.global_config_list(ui, Some(&device_scope));
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong(uu_i18n::text("设备专用配置"));
            if ui.add(theme::secondary_button(uu_i18n::text("新建配置…")).small()).clicked() { self.edit_client_config(profile, None, false); }
        });
        if profile.client_configs.is_empty() { muted(ui, uu_i18n::text("这台设备还没有专用配置。")); }
        self.client_preset_rows(ui, &device_scope, &profile.client_configs, self.shared_presets.is_ok().then_some(&ClientEditorScope::Global));
    }

    fn global_config_list(&mut self, ui: &mut egui::Ui, copy_to: Option<&ClientEditorScope>) {
        ui.horizontal_wrapped(|ui| {
            ui.strong(uu_i18n::text("全局配置"));
            if ui.add_enabled(self.shared_presets.is_ok(), theme::secondary_button(uu_i18n::text("新建全局配置…")).small()).clicked() {
                self.edit_named_client_config(ClientEditorScope::Global, None, false);
            }
        });
        if let Err(error) = &self.shared_presets {
            ui.colored_label(theme::palette(ui.visuals()).danger, error.to_string());
            return;
        }
        let configs = self.global_client_presets().to_vec();
        if configs.is_empty() { muted(ui, uu_i18n::text("还没有共享预设。新建后，每台设备都可以选择。")); }
        self.client_preset_rows(ui, &ClientEditorScope::Global, &configs, copy_to);
    }

    fn client_preset_rows(&mut self, ui: &mut egui::Ui, scope: &ClientEditorScope,
        configs: &[NamedClientSettings], copy_to: Option<&ClientEditorScope>) {
        for value in configs {
            ui.push_id((scope, &value.id), |ui| {
                ui.horizontal(|ui| {
                    let text_width=(ui.available_width()-28.-ui.spacing().item_spacing.x).max(60.);
                    ui.allocate_ui_with_layout(egui::vec2(text_width,40.),egui::Layout::top_down(egui::Align::Min),|ui| {
                        ui.set_min_size(ui.available_size());
                        ui.add(egui::Label::new(egui::RichText::new(&value.name).strong()).truncate()).on_hover_text(&value.name);
                        muted(ui, format!("{} FPS · {}", value.settings.fps, value.settings.codec.label()));
                    });
                    let more=uu_plugin_sdk::ui::icon_menu(ui,uu_plugin_sdk::ui::Icon::More,uu_i18n::text("更多"),|ui| {
                        if theme::menu_action(ui,true,uu_i18n::text("编辑配置")).clicked(){self.edit_named_client_config(scope.clone(),Some(value.clone()),false);ui.close_menu();}
                        if theme::menu_action(ui,true,uu_i18n::text("复制")).clicked(){self.edit_named_client_config(scope.clone(),Some(value.clone()),true);ui.close_menu();}
                        if let Some(target) = copy_to {
                            let label = if *target == ClientEditorScope::Global { "复制为全局配置" } else { "复制到此设备" };
                            if theme::menu_action(ui, true, uu_i18n::text(label)).clicked() {
                                self.edit_named_client_config(target.clone(), Some(value.clone()), true);
                                ui.close_menu();
                            }
                        }
                        if theme::menu_action(ui,true,uu_i18n::text("删除")).clicked(){
                            if let Some(store)=&self.store {
                                let result = match scope {
                                    ClientEditorScope::Global => store.remove_global_client_preset(&value.id),
                                    ClientEditorScope::Device(id) => store.remove_client_config(id, &value.id),
                                    ClientEditorScope::Default => unreachable!(),
                                };
                                match result {
                                    Ok(()) => self.refresh(),
                                    Err(error) => self.feedback.error(self.device_scope(), uu_i18n::format!("无法删除配置：{e:#}",e=error)),
                                }
                            }
                            ui.close_menu();
                        }
                    });
                    #[cfg(test)]
                    if matches!(scope, ClientEditorScope::Device(_)) {
                        ui.ctx().data_mut(|data|data.insert_temp(egui::Id::new(("config-more",&value.id)),more.response.rect));
                    }
                    #[cfg(not(test))]
                    let _=more;
                });
            });
        }
    }

    pub(super) fn confirm_device_removal(&mut self, profile: &Profile) {
        self.menus.remove = Some(profile.id.clone()); self.menus.error.clear();
    }

    pub(super) fn device_menu_dialogs(&mut self, ctx: &egui::Context) {
        if let Some(manager) = self.menus.configs.clone() {
            let mut open = true;
            let profile = match &manager {
                ConfigManager::Device(id) => self.book.device(id).ok().cloned(),
                ConfigManager::Global => None,
            };
            if profile.is_some() || matches!(manager, ConfigManager::Global) {
                let title = if profile.is_some() { "管理串流配置" } else { "管理全局串流配置" };
                crate::ui::back::window(ctx, "device-config-manager", uu_i18n::text(title), &mut open)
                    .collapsible(false).default_width((ctx.screen_rect().width() - 80.).clamp(300., 620.))
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.add_enabled_ui(self.client_editor.is_none(), |ui| {
                            egui::ScrollArea::vertical().max_height((ctx.screen_rect().height()-180.).max(160.)).show(ui, |ui| {
                                if let Some(profile) = profile.as_ref() {
                                    ui.strong(&profile.name);
                                    self.client_config_list(ui, profile);
                                } else {
                                    muted(ui, uu_i18n::text("在设备的串流配置中选择共享预设，各设备可以选不同的配置。"));
                                    if ui.add(theme::secondary_button(uu_i18n::text("编辑全局默认")).small()).clicked() {
                                        self.edit_global_client_config();
                                    }
                                    self.global_config_list(ui, None);
                                }
                            });
                        });
                    });
            } else { open = false; }
            if !open { self.menus.configs = None; }
        }
        if let Some(id) = self.menus.remove.clone() {
            let mut open = true; let mut remove = false; let mut cancel = false;
            if let Ok(profile) = self.book.device(&id) {
                crate::ui::back::window(ctx, "device-remove-confirmation", uu_i18n::text("移除此设备…"), &mut open)
                    .collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO).show(ctx, |ui| {
                        ui.label(uu_i18n::format!("移除设备“{}”？", profile.name));
                        ui.label(uu_i18n::text("仅移除本地记录，现有串流和被控端授权不受影响。"));
                        if !self.menus.error.is_empty() { ui.colored_label(theme::palette(ui.visuals()).danger, &self.menus.error); }
                        ui.horizontal(|ui| {
                            remove = ui.add(theme::danger_button(uu_i18n::text("确认移除"))).clicked();
                            cancel = ui.add(theme::secondary_button(uu_i18n::text("取消"))).clicked();
                        });
                    });
            } else { open = false; }
            if remove {
                let result = self.store.as_ref().ok_or_else(|| anyhow::anyhow!(uu_i18n::text("设备配置不可用"))).and_then(|store| store.forget(&id));
                match result {
                    Ok(()) => {
                        crate::device_login_secret::forget_in_background(self.service_config.clone(), vec![id.clone()]);
                        if matches!(&self.route.device, DeviceView::Details(current) if current == &id) { self.route.device = DeviceView::List; }
                        if matches!(&self.menus.configs, Some(ConfigManager::Device(owner)) if owner == &id) { self.menus.configs = None; }
                        if self.client_editor.as_ref().is_some_and(|editor| matches!(&editor.scope, ClientEditorScope::Device(owner) if owner == &id)) {
                            self.client_editor = None;
                        }
                        self.refresh(); open = false;
                    }
                    Err(error) => self.menus.error = error.to_string(),
                }
            }
            if !open || cancel { self.menus.remove = None; self.menus.error.clear(); }
        }
    }
}

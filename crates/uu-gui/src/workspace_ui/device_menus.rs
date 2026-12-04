//! Device actions and library actions have separate menus and share saved state.
use super::{compact_context_menu, muted, theme, Action, DeviceView, Info, Profile, Route, Workspace, COMPACT_CONTEXT_MENU_WIDTH};
use eframe::egui;
use uu_core::device_book::{Destination, LaunchConfig};
use uu_core::internet::PathPolicy;

#[derive(Default)]
pub(super) struct State {
    configs: Option<String>,
    remove: Option<String>,
    error: String,
    page: Option<MenuPage>,
}

#[derive(Clone, Copy)]
enum MenuPage { Routes, Configs }

impl State {
    pub(super) fn reset_navigation(&mut self) { self.page = None; }
}

fn flyouts_fit(ui: &egui::Ui) -> bool {
    // egui 0.29 only opens submenus to the right, then shifts their windows
    // back into the screen. Use the same pane when either row would overlap.
    let margin = egui::Frame::menu(ui.style()).total_margin();
    ui.max_rect().right() + margin.right + ui.spacing().menu_spacing
        + COMPACT_CONTEXT_MENU_WIDTH + margin.sum().x <= ui.ctx().screen_rect().right()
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

    pub(super) fn device_menu(&mut self, ui: &mut egui::Ui, profile: &Profile, actions: &mut Vec<Action>) {
        compact_context_menu(ui);
        let routes: Vec<_> = profile.routes.iter().filter(|route| self.route_visible(route)).collect();
        let connectable = routes.iter().any(|route| route.id == profile.selected_route);
        if let Some(page) = self.menus.page {
            if theme::menu_action(ui, true, format!("‹ {}", uu_i18n::text("返回"))).clicked() {
                self.menus.page = None;
            }
            ui.separator();
            egui::ScrollArea::vertical().max_height(ui.ctx().screen_rect().height() * 0.65)
                .show(ui, |ui| match page {
                    MenuPage::Routes => self.route_options(ui, profile, &routes),
                    MenuPage::Configs => self.config_options(ui, profile, connectable, actions),
                });
            return;
        }
        if theme::menu_action(ui, connectable, uu_i18n::text("连接此设备")).clicked() {
            actions.push(Action::Open(profile.id.clone(), LaunchConfig::Selected)); ui.close_menu();
        }
        let flyouts = flyouts_fit(ui);
        let route_label = uu_i18n::text("连接方式");
        if flyouts {
            ui.add_enabled_ui(!routes.is_empty(), |ui| {
                ui.menu_button(route_label, |ui| self.route_options(ui, profile, &routes));
            });
        } else if theme::menu_action_hint(ui, !routes.is_empty(), route_label, "›").clicked() {
            self.menus.page = Some(MenuPage::Routes);
        }
        ui.separator();
        let config_label = uu_i18n::text("串流配置");
        if flyouts {
            ui.menu_button(config_label, |ui| self.config_options(ui, profile, connectable, actions));
        } else if theme::menu_action_hint(ui, true, config_label, "›").clicked() {
            self.menus.page = Some(MenuPage::Configs);
        }
        ui.separator();
        if theme::menu_action(ui, true, uu_i18n::text("刷新在线状态")).clicked() {
            self.presence.refresh(); ui.close_menu();
        }
        if theme::menu_action(ui, true, uu_i18n::text("设备详情…")).clicked() {
            self.route.device = DeviceView::Details(profile.id.clone()); ui.close_menu();
        }
        ui.separator();
        if theme::menu_action(ui, self.store.is_some(), uu_i18n::text("移除此设备…")).clicked() {
            self.confirm_device_removal(profile); ui.close_menu();
        }
    }

    fn route_options(&mut self, ui: &mut egui::Ui, profile: &Profile, routes: &[&Route]) {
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
                self.refresh(); ui.close_menu();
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
                        ui.close_menu();
                    }
                }
            }
        }
    }

    fn config_options(&mut self, ui: &mut egui::Ui, profile: &Profile, connectable: bool, actions: &mut Vec<Action>) {
        compact_context_menu(ui);
        for (id, name) in std::iter::once((None, uu_i18n::text("默认配置")))
            .chain(profile.client_configs.iter().map(|value| (Some(value.id.clone()), value.name.as_str()))) {
            let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
            let (select, start) = ui.push_id(&id, |ui| {
                ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let button = theme::secondary_button(uu_i18n::text("串流")).small();
                    let start = ui.add_enabled(connectable, button).clicked();
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    let select = theme::selectable_label(ui, profile.selected_client == id, name).on_hover_text(name).clicked();
                    (select, start)
                }).inner
            }).inner;
            if start {
                let config = id.map_or(LaunchConfig::GlobalDefault, LaunchConfig::Named);
                actions.push(Action::Open(profile.id.clone(), config));
                ui.close_menu();
            } else if select {
                if let Some(store) = &self.store {
                    if let Err(error) = store.select_client_config(&profile.id, id) {
                        self.feedback.error(self.device_scope(), uu_i18n::format!("无法选择配置：{e:#}", e=error));
                    }
                }
                self.refresh(); ui.close_menu();
            }
        }
        ui.separator();
        if theme::menu_action(ui, true, uu_i18n::text("编辑当前配置…")).clicked() {
            self.edit_selected_client_config(profile); ui.close_menu();
        }
        if theme::menu_action(ui, true, uu_i18n::text("新建配置…")).clicked() {
            self.edit_client_config(profile, None, false); ui.close_menu();
        }
        if theme::menu_action(ui, true, uu_i18n::text("管理配置…")).clicked() {
            self.menus.configs = Some(profile.id.clone()); ui.close_menu();
        }
    }


    pub(super) fn edit_selected_client_config(&mut self, profile: &Profile) {
        if let Some(value) = profile.client_configs.iter().find(|value| Some(&value.id) == profile.selected_client.as_ref()) {
            self.edit_client_config(profile, Some(value.clone()), false);
        } else {
            self.edit_global_client_config();
        }
    }

    pub(super) fn client_config_list(&mut self, ui: &mut egui::Ui, profile: &Profile) {
        ui.horizontal(|ui| {
            ui.strong(uu_i18n::text("串流配置"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui| {
                if ui.add(theme::secondary_button(uu_i18n::text("新建配置…")).small()).clicked() { self.edit_client_config(profile, None, false); }
            });
        });
        ui.add_space(8.);
        self.client_config_picker(ui, profile);
        muted(ui, uu_i18n::text("修改配置只影响下次连接。"));
        if !profile.client_configs.is_empty() {ui.add_space(6.);ui.separator();}
        for value in &profile.client_configs {
            ui.push_id(&value.id, |ui| {
                ui.horizontal(|ui| {
                    let text_width=(ui.available_width()-28.-ui.spacing().item_spacing.x).max(60.);
                    ui.allocate_ui_with_layout(egui::vec2(text_width,40.),egui::Layout::top_down(egui::Align::Min),|ui| {
                        ui.set_min_size(ui.available_size());
                        ui.add(egui::Label::new(egui::RichText::new(&value.name).strong()).truncate()).on_hover_text(&value.name);
                        muted(ui, format!("{} FPS · {}", value.settings.fps, value.settings.codec.label()));
                    });
                    let more=uu_plugin_sdk::ui::icon_menu(ui,uu_plugin_sdk::ui::Icon::More,uu_i18n::text("更多"),|ui| {
                        if theme::menu_action(ui,true,uu_i18n::text("编辑配置")).clicked(){self.edit_client_config(profile,Some(value.clone()),false);ui.close_menu();}
                        if theme::menu_action(ui,true,uu_i18n::text("复制")).clicked(){self.edit_client_config(profile,Some(value.clone()),true);ui.close_menu();}
                        if theme::menu_action(ui,true,uu_i18n::text("删除")).clicked(){
                            if let Some(store)=&self.store {match store.remove_client_config(&profile.id,&value.id){
                                Ok(())=>self.refresh(),
                                Err(error)=>self.feedback.error(self.device_scope(),uu_i18n::format!("无法删除配置：{e:#}",e=error)),
                            }}
                            ui.close_menu();
                        }
                    });
                    #[cfg(test)]
                    ui.ctx().data_mut(|data|data.insert_temp(egui::Id::new(("config-more",&value.id)),more.response.rect));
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
        if let Some(id) = self.menus.configs.clone() {
            let mut open = true;
            if let Ok(profile) = self.book.device(&id).cloned() {
                egui::Window::new(uu_i18n::text("管理串流配置")).id("device-config-manager".into()).open(&mut open)
                    .collapsible(false).default_width(620.).anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.strong(&profile.name);
                        ui.add_enabled_ui(self.client_editor.is_none(), |ui| {
                            egui::ScrollArea::vertical().max_height((ctx.screen_rect().height()-180.).max(160.)).show(ui, |ui| { self.client_config_list(ui, &profile); });
                        });
                    });
            } else { open = false; }
            if !open { self.menus.configs = None; }
        }
        if let Some(id) = self.menus.remove.clone() {
            let mut open = true; let mut remove = false; let mut cancel = false;
            if let Ok(profile) = self.book.device(&id) {
                egui::Window::new(uu_i18n::text("移除此设备…")).id("device-remove-confirmation".into()).open(&mut open)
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
                        if matches!(&self.route.device, DeviceView::Details(current) if current == &id) { self.route.device = DeviceView::List; }
                        if self.menus.configs.as_ref() == Some(&id) { self.menus.configs = None; }
                        if self.client_editor.as_ref().is_some_and(|editor| editor.device == id) { self.client_editor = None; }
                        self.refresh(); open = false;
                    }
                    Err(error) => self.menus.error = error.to_string(),
                }
            }
            if !open || cancel { self.menus.remove = None; self.menus.error.clear(); }
        }
    }
}

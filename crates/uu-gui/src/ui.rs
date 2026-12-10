//! Application navigation and provider-independent streaming surfaces.
use super::App;
use eframe::egui::{self,Color32 as C,Pos2,Rect,Response,RichText,Sense,Stroke,Vec2};
pub(super) use uu_plugin_sdk::ui::*;
pub(super) fn logo(p: &egui::Painter, rect: Rect) {
    super::brand::paint_logo(p, rect);
}

impl App {
    #[cfg(test)]
    pub(super) fn preview_title_bar(&mut self,ctx:&egui::Context) { self.title_bar(ctx); }
    fn title_bar(&mut self, ctx: &egui::Context) {
        let page = self.workspace.route.page;
        let wallpaper_root = page == super::workspace_ui::Page::Devices
            && matches!(self.workspace.route.device, super::workspace_ui::DeviceView::List)
            && self.preferences.wallpaper_enabled;
        let detail_name = match (&self.workspace.route.device, page) {
            (super::workspace_ui::DeviceView::Details(id), super::workspace_ui::Page::Devices) => {
                self.workspace.book.device(id).ok().map(|device| device.name.clone())
            }
            _ => None,
        };
        let current = match page {
            super::workspace_ui::Page::Devices => uu_i18n::text("设备列表").to_owned(),
            super::workspace_ui::Page::Services => uu_i18n::text("服务管理").into(),
            super::workspace_ui::Page::Plugin => self.workspace.route.plugin.as_ref().and_then(|(id,page)|self.plugins.pages(uu_plugin_sdk::Placement::Navigation).into_iter().find(|(p,x)|p==id&&&x.id==page).map(|(_,p)|p.title)).unwrap_or_else(||uu_i18n::text("插件").into()),
            super::workspace_ui::Page::Settings => uu_i18n::text("应用设置").into(),
        };
        #[cfg(windows)]
        let running = self.workspace.background_service.online();
        #[cfg(not(windows))]
        let running = self.workspace.host.running();
        let session_center_running = running || self.workspace.host.running();
        let failed = self
            .workspace
            .host
            .statuses()
            .iter()
            .any(|(_, status)| matches!(status, uu_core::device_internet::EndpointStatus::Error(_)));
        let navigation_pages=self.plugins.pages(uu_plugin_sdk::Placement::Navigation);
        let update = self.software_updates.version().map(|tag| uu_i18n::format!("有新版本 {}", tag));
        egui::TopBottomPanel::top("home-title")
            .exact_height(58.0)
            .frame(
                egui::Frame::none()
                    .fill(if wallpaper_root {
                        C::TRANSPARENT
                    } else {
                        super::theme::palette(&ctx.style().visuals).card
                    })
                    .inner_margin(egui::Margin::symmetric(16.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let title_color = if wallpaper_root { C::WHITE } else { super::theme::palette(ui.visuals()).text };
                    let count=7+navigation_pages.len()+usize::from(update.is_some());
                    let controls_width=count as f32*super::theme::TOOLBAR_HEIGHT
                        +count.saturating_sub(1) as f32*ui.spacing().item_spacing.x+4.0;
                    let title_width=(ui.available_width()-controls_width-ui.spacing().item_spacing.x).max(0.0);
                    ui.allocate_ui_with_layout(egui::vec2(title_width,super::theme::TOOLBAR_HEIGHT),egui::Layout::left_to_right(egui::Align::Center),|ui| {
                        let (slot, response) = ui.allocate_exact_size(
                            egui::Vec2::splat(super::theme::TOOLBAR_HEIGHT), Sense::click_and_drag());
                        let rect=Rect::from_center_size(slot.center(),egui::Vec2::splat(super::theme::TOOLBAR_FACE));
                        logo(ui.painter(), rect);
                        let response=response.on_hover_text(super::build_info::version_tooltip(&self.build_label));
                        if response.clicked() {
                            self.select_workspace_page(super::workspace_ui::Page::Devices);
                        }
                        if response.drag_started() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        let separator_color = if wallpaper_root {
                            C::from_white_alpha(190)
                        } else {
                            super::theme::palette(ui.visuals()).muted
                        };
                        if ctx.screen_rect().width() >= 520.0 {
                            ui.label(RichText::new(super::brand::NAME).size(18.0).strong().color(title_color));
                            ui.label(RichText::new("/").size(17.0).color(separator_color));
                        }
                        if let Some(name) = detail_name {
                            if ui.link(RichText::new(uu_i18n::text("设备列表")).size(17.0)).clicked() {
                                self.workspace.route.device = super::workspace_ui::DeviceView::List;
                            }
                            ui.label(RichText::new("/").size(17.0).color(separator_color));
                            ui.add(egui::Label::new(RichText::new(name).size(17.0).color(title_color)).truncate());
                        } else {
                            ui.add(
                                egui::Label::new(RichText::new(current).size(17.0).color(title_color))
                                    .truncate(),
                            );
                        }
                        let space=ui.available_width().max(0.0);
                        let (_, drag) =
                            ui.allocate_exact_size(egui::vec2(space, super::theme::TOOLBAR_HEIGHT), Sense::click_and_drag());
                        if drag.drag_started() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if drag.double_clicked() {
                            self.toggle_maximized(ctx);
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button_tinted(ui, Icon::Close, uu_i18n::text("关闭"), false, title_color).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if icon_button_tinted(ui, Icon::Max, uu_i18n::text("最大化 / 还原"), false, title_color).clicked() {
                            self.toggle_maximized(ctx);
                        }
                        if icon_button_tinted(ui, Icon::Min, uu_i18n::text("最小化"), false, title_color).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        ui.add_space(4.0);
                        if icon_button_tinted(
                            ui,
                            Icon::Settings,
                            uu_i18n::text("应用设置"),
                            page == super::workspace_ui::Page::Settings,
                            if wallpaper_root { C::WHITE } else { super::theme::palette(ui.visuals()).text },
                        )
                        .clicked()
                        {
                            self.select_workspace_page(super::workspace_ui::Page::Settings);
                        }
                        if let Some(update) = &update {
                            let color = if wallpaper_root { C::WHITE } else { super::theme::palette(ui.visuals()).accent };
                            if icon_button_tinted(ui, Icon::Refresh, update, false, color).clicked() {
                                self.select_workspace_page(super::workspace_ui::Page::Settings);
                                self.workspace.route.settings = super::workspace_ui::SettingsView::About;
                            }
                        }
                        for (id,page) in navigation_pages {
                            let selected=self.workspace.route.page==super::workspace_ui::Page::Plugin&&self.workspace.route.plugin.as_ref()==Some(&(id.clone(),page.id.clone()));
                            if icon_button_tinted(ui,page.icon.unwrap_or(Icon::Extension),&page.title,selected,title_color).clicked(){self.select_plugin_page(id,page.id);}
                        }
                        let selected = page == super::workspace_ui::Page::Services;
                        let color = if failed {
                            super::theme::palette(ui.visuals()).danger
                        } else if running {
                            super::theme::palette(ui.visuals()).success
                        } else {
                            super::theme::palette(ui.visuals()).warning
                        };
                        let response=icon_button_tinted(ui,Icon::Globe,uu_i18n::text("服务管理"),selected,color);
                        if response
                            .on_hover_text(if failed {
                                uu_i18n::text("服务管理 · 部分入口异常")
                            } else if running {
                                uu_i18n::text("服务管理 · 运行中")
                            } else {
                                uu_i18n::text("服务管理 · 已停止")
                            })
                            .clicked()
                        {
                            self.select_workspace_page(super::workspace_ui::Page::Services);
                        }
                        let session_color = if session_center_running {
                            super::theme::palette(ui.visuals()).accent
                        } else {
                            super::theme::palette(ui.visuals()).muted
                        };
                        let shortcut = self
                            .preferences
                            .hotkeys
                            .label(uu_core::hotkeys::Action::SessionCenter);
                        #[cfg(windows)]
                        let shortcut = if !self.preferences.hotkeys.chords(uu_core::hotkeys::Action::SessionCenter).is_empty()
                            && !super::platform::session_center_global_registered()
                        {
                            uu_i18n::format!("{}（系统热键不可用）", shortcut)
                        } else { shortcut };
                        if icon_button_tinted(
                            ui,
                            Icon::Person,
                            uu_i18n::text("会话中心"),
                            false,
                            session_color,
                        )
                        .on_hover_text(format!(
                            "{} · {}{}",
                            uu_i18n::text("显示悬浮会话中心"),
                            shortcut,
                            if session_center_running {
                                ""
                            } else {
                                uu_i18n::text(" · 本机服务未运行")
                            }
                        ))
                        .clicked()
                        {
                            self.host_sessions.open();
                        }
                        if icon_button_tinted(
                            ui,
                            Icon::Desktop,
                            uu_i18n::text("设备列表"),
                            page == super::workspace_ui::Page::Devices,
                            if wallpaper_root { C::WHITE } else { super::theme::palette(ui.visuals()).text },
                        )
                        .clicked()
                        {
                            self.select_workspace_page(super::workspace_ui::Page::Devices);
                        }
                    });
                });
            });
    }

    pub(super) fn home_ui(&mut self, ctx: &egui::Context) {
        if self.workspace.route.page==super::workspace_ui::Page::Plugin&&!self.workspace.route.plugin.as_ref().is_some_and(|(id,page)|self.plugins.has_page(id,page,uu_plugin_sdk::Placement::Navigation)){self.workspace.route.page=super::workspace_ui::Page::Devices;}
        if self.workspace.route.page == super::workspace_ui::Page::Devices
            && matches!(self.workspace.route.device, super::workspace_ui::DeviceView::List)
        {
            self.background.sync(&self.preferences, ctx);
            self.background.paint_background(ctx, ctx.screen_rect());
        }
        // Settings can refresh a draft source without displaying the devices
        // page; keep consuming that request and its repaint notifications.
        self.background.poll(ctx);
        self.title_bar(ctx);
        match self.workspace.route.page {
            super::workspace_ui::Page::Devices | super::workspace_ui::Page::Services => {
                self.workspace_home(ctx)
            }
            super::workspace_ui::Page::Plugin => self.plugin_page_ui(ctx),
            super::workspace_ui::Page::Settings => self.settings_home(ctx),
        }
        super::window::paint_frame(ctx);
    }

    pub(super) fn stream_ui(&mut self, ctx: &egui::Context, events: &[egui::Event], mut input_trace: Option<&mut super::input_trace::Update>) {
        self.poll_remote_lock(ctx);
        self.poll_remote_hdr();
        if !self.fullscreen { self.connection_bar(ctx); }
        let was_open = self.stream_menu.owns_input(self.fullscreen) || self.displays.menu_open;
        let mut controls = self.stream_controls(ctx);
        self.handle_stream_file_drop(ctx);
        if let Some(card) = self.paint_transfer_hud(ctx) {
            controls.push(card);
        }
        super::window::exclude_resize_border(ctx, self.fullscreen, &mut controls);
        let control_pointer = !self.mouse_captured && ctx.input(|i|i.pointer.hover_pos().is_some_and(|p|controls.iter().any(|r|r.contains(p))));
        let picture_blocked = self.displays.menu_open || self.local_dialog_open() || self.window_edge_active || was_open || self.stream_menu.owns_input(self.fullscreen) || control_pointer
            || self.workspace_tabs.as_ref().is_some_and(|tabs|tabs.owns_input(ctx));
        let controls_active = picture_blocked || !self.input_ready();
        let mut messages = Vec::new();
        egui::CentralPanel::default().frame(egui::Frame::none().fill(C::BLACK)).show(ctx,|ui| {
            ui.set_clip_rect(ui.max_rect());
            let rect=ui.available_rect_before_wrap();ui.allocate_rect(rect,Sense::hover());
            let chosen=(!self.displays.waiting_binding()&&self.textures.contains_key(&self.selected_track)).then_some(self.selected_track);
            if chosen.is_some() {
                let fallback=self.controller.as_ref().and_then(|h|*h.stats.native_encoder_fallback.lock().unwrap());
                if fallback!=self.native_ui.fallback {
                    self.native_ui.fallback=fallback;
                    if let Some(fallback)=fallback {self.native_ui.feedback.report(super::ui_feedback::Scope::Stream,super::ui_feedback::Kind::Info,super::native_ui::fallback_message(fallback));}
                    else {self.native_ui.feedback.clear();}
                }
                self.native_ui.feedback.expire(std::time::Instant::now());self.native_ui.feedback.tick(ctx);
            }
            if let Some(track)=chosen {
                let input_screen = self.input_screen(track);
                let texture=&self.textures[&track];let size=texture.size_vec2();let scale=(rect.width()/size.x).min(rect.height()/size.y);
                let draw=Rect::from_center_size(rect.center(),size*scale);
                let native_cursor=self.uses_engine_controls()&&self.controller.as_ref().is_some_and(|h|h.stats.native_cursor.supported());
                let cursor=if self.uses_engine_controls()&&self.preferences.cursor_mode.remote(){self.controller.as_ref().and_then(|h|h.stats.native_cursor.snapshot())}else{None};
                texture.set_native_cursor(cursor);
                texture.paint(ui,draw);
                if self.unpresented.remove(&track) { texture.record_new_image();*self.frame_count.entry(track).or_insert(0) += 1; }
                let pointer=ctx.input(|i|i.pointer.hover_pos());
                let hud_pointer=self.paint_hud(ui,rect);
                if let Some(card) = self.hud_cache.control_rect().filter(|_| self.hud) { controls.push(card); }
                let controls_active=controls_active||hud_pointer;
                let picture_pressed = events.iter().any(|ev|matches!(ev, egui::Event::PointerButton {pos, pressed:true, ..}
                    if draw.contains(*pos) && !controls.iter().any(|r| r.contains(*pos))));
                if picture_pressed && self.active_session && self.input_capture.activate_picture(self.input_conditions(ctx),was_open) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    self.platform.focus_window();
                }
                let conditions=self.input_conditions(ctx);
                let surface = (!was_open && !conditions.local_ui).then(|| self.drag_surface()).flatten();
                if let Some(surface) = surface {
                    self.drag_route.picture = Some(super::stream_workspace::DragPicture::new(draw, ctx.pixels_per_point(), &controls, surface));
                }
                let origin = surface.filter(|_| conditions.focused && self.drag_route.has_targets()).map(|surface| super::input::DragOrigin {
                    surface, draw, viewport: ctx.input(|i|i.viewport().inner_rect), pixels_per_point: ctx.pixels_per_point(),
                });
                // Hit-test local controls at each event's position. Crossing
                // a floating control or window edge cannot end a remote drag.
                let pointer_allowed=self.input_capture.pointer(conditions,was_open);
                if let Some(trace)=input_trace.as_deref_mut() {
                    use super::input_trace::{Gate,Gates};
                    let mut gates=Gates::default();
                    gates.set(Gate::NotRequested,!self.input_capture.requested());
                    gates.set(Gate::NotReady,!conditions.ready||(controls_active&&!picture_blocked&&!hud_pointer));
                    gates.set(Gate::NotFocusedOrActive,!conditions.focused);
                    gates.set(Gate::ViewOnly,conditions.view_only);
                    gates.set(Gate::LocalUi,conditions.local_ui);
                    gates.set(Gate::LocalControls,picture_blocked||hud_pointer);
                    let relative_wait=self.preferences.relative_mouse&&!self.mouse_captured;
                    gates.set(Gate::RelativeNotCaptured,relative_wait);
                    trace.pointer(events,self.preferences.relative_mouse,pointer_allowed&&!relative_wait,gates);
                }
                if pointer_allowed {
                    if self.preferences.relative_mouse {
                        self.pointer.cancel_activation();
                        if self.mouse_captured {messages.extend(self.pointer.events_relative(events));}
                    } else {
                        let route = &self.drag_route;
                        let target_at = |pos| route.target_at(&self.platform, ctx.pixels_per_point(), pos);
                        if let Some(origin) = origin {
                            messages.extend(self.pointer.resume_drag(events, origin, &controls, std::time::Instant::now(),
                                |button| super::stream_workspace::DragRoute::still_pressed(&self.platform, button), target_at));
                        } else {
                            self.pointer.cancel_activation();
                        }
                        messages.extend(self.pointer.desktop_events(events, draw, pointer, &controls, route.has_targets(), target_at));
                    }
                } else if let Some(origin) = origin.filter(|_| !conditions.ready) {
                    if self.pointer.holding() {
                        messages.extend(self.pointer.release_all(input_screen).into_iter().map(super::input::PointerAction::Input));
                    }
                    self.pointer.wait_for_grant(events, origin, &controls, std::time::Instant::now());
                } else {
                    messages.extend(self.pointer.release_all(input_screen).into_iter().map(super::input::PointerAction::Input));
                }
                let remote_available=if self.uses_engine_controls(){native_cursor}else{self.remote_cursor_active};
                let local_cursor=self.preferences.cursor_mode.local_visible(remote_available);
                if !local_cursor && !controls_active && pointer.is_some_and(|p|draw.contains(p)) {ctx.set_cursor_icon(egui::CursorIcon::None);}
                if !self.uses_engine_controls() && local_cursor && !self.preferences.relative_mouse && !controls_active {
                    let revision=self.cursor.revision();
                    let shape=self.controller.as_ref().and_then(|h|h.stats.cursor.lock().unwrap().as_ref().filter(|(r,_)|*r!=revision).cloned());
                    self.cursor.paint(ctx,shape,pointer,draw,input_screen,self.platform.cursor_size(ctx));
                }
            }else{
                messages.extend(self.pointer.release_all(self.input_screen(self.selected_track)).into_iter().map(super::input::PointerAction::Input));
                if let Some(trace)=input_trace.as_deref_mut() {trace.skip(self.preferences.relative_mouse,super::input_trace::Gate::NoVideo);}
                let center=rect.center();
                let message=Rect::from_center_size(center-egui::vec2(0.0,24.0),egui::vec2((rect.width()-48.0).clamp(1.0,640.0),80.0));
                ui.put(message,egui::Label::new(RichText::new(self.displays.connection_error().unwrap_or_else(||if !self.displays.notice.is_empty(){&self.displays.notice}else{&self.status})).size(16.0).color(C::from_rgb(180,190,205))).wrap());
                if self.controller.is_some() && self.displays.connection_error().is_none() {
                    if self.displays.ready() || self.displays.switching() {
                        ui.put(Rect::from_center_size(center+egui::vec2(0.0,44.0),egui::vec2(24.0,24.0)),egui::Spinner::new());
                    } else if let Some(id)=self.displays.selected {
                        if ui.put(Rect::from_center_size(center+egui::vec2(0.0,44.0),egui::vec2(156.0,34.0)),super::theme::secondary_button(uu_i18n::text("重试当前显示器"))).clicked(){self.select_remote_screen(id);}
                    }
                    if !self.controller.closing() && ui.put(Rect::from_center_size(center+egui::vec2(0.0,94.0),egui::vec2(116.0,34.0)),super::theme::secondary_button(uu_i18n::text("取消连接"))).clicked(){self.disconnect();}
                } else {
                    let offer = self.offered_clone_refresh();
                    if let Some(offer) = offer {
                        let hz = format!("{:.3}", f64::from(offer.available.refresh_millihz) / 1000.0);
                        let label = uu_i18n::format!("以 {hz} Hz 继续");
                        let button = Rect::from_center_size(center + egui::vec2(0.0, 54.0), egui::vec2(208.0, 36.0));
                        if ui.add_enabled_ui(self.controller.is_none(), |ui| ui.put(button, super::theme::primary_button(label))).inner.clicked() {
                            self.accept_clone_refresh();
                        }
                    }
                    let row = if offer.is_some() { 100.0 } else { 54.0 };
                    let reconnect = if offer.is_some() {
                        super::theme::secondary_button(uu_i18n::text("重新连接"))
                    } else {
                        super::theme::primary_button(uu_i18n::text("重新连接"))
                    };
                    if ui.add_enabled_ui(self.controller.is_none(),|ui|ui.put(Rect::from_center_size(center+egui::vec2(-70.0,row),egui::vec2(124.0,36.0)),reconnect)).inner.clicked(){self.connect();}
                    if ui.put(Rect::from_center_size(center+egui::vec2(70.0,row),egui::vec2(124.0,36.0)),super::theme::secondary_button(uu_i18n::text("断开此会话"))).clicked(){
                        if let Some(tabs)=&self.workspace_tabs {tabs.actions.borrow_mut().push(super::stream_workspace::Action::Close(tabs.active));}else{self.disconnect();}
                    }
                    if let Some(error)=self.displays.connection_error() {
                        if ui.put(Rect::from_center_size(center+egui::vec2(0.0,row+50.0),egui::vec2(156.0,34.0)),super::theme::secondary_button(uu_i18n::text("复制错误信息"))).clicked(){ui.ctx().copy_text(error.to_owned());}
                    }
                }
            }
            let notice=if !self.displays.notice.is_empty(){self.displays.notice.as_str()}else{self.native_ui.feedback.text()};
            if chosen.is_some() && !notice.is_empty() {
                let notice=Rect::from_center_size(rect.center_top()+egui::vec2(0.0,38.0),egui::vec2((rect.width()-40.0).clamp(1.0,480.0),44.0));
                ui.painter().rect_filled(notice,6.0,C::from_black_alpha(160));
                let text=if !self.displays.notice.is_empty(){self.displays.notice.as_str()}else{self.native_ui.feedback.text()};
                ui.put(notice,egui::Label::new(RichText::new(text).color(C::WHITE)).wrap());
            }
            if chosen.is_none() { self.paint_hud(ui, rect); }

        });
        for action in messages {
            match action {
                super::input::PointerAction::Input(message) => {
                    if let Some(trace)=input_trace.as_deref_mut() {trace.handed(&message);}
                    self.send_input(message, 15);
                }
                super::input::PointerAction::Drag(point) => {
                    if let Some(sender) = self.controller.as_ref().and_then(|h| h.native_input.as_ref()) {
                        if sender.drag_absolute(point.surface, point.x, point.y).is_err() {
                            self.recover_input("native_queue_reset");
                            break;
                        }
                    }
                }
            }
        }
    }
}

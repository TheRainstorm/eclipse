//! Application navigation and provider-independent streaming surfaces.
use super::App;
use eframe::egui::{self, Color32 as C, Rect, RichText, Sense};
pub(crate) mod back;
mod navigation;
pub(super) use uu_plugin_sdk::ui::*;
pub(super) fn logo(p: &egui::Painter, rect: Rect) {
    super::brand::paint_logo(p, rect);
}

impl App {
    #[cfg(test)]
    pub(super) fn preview_title_bar(&mut self,ctx:&egui::Context) { self.title_bar(ctx); }
    pub(super) fn home_ui(&mut self, ctx: &egui::Context) {
        if self.workspace.route.page==super::workspace_ui::Page::Plugin&&!self.workspace.route.plugin.as_ref().is_some_and(|(id,page)|self.plugins.has_page(id,page,uu_plugin_sdk::Placement::Navigation)){self.workspace.route.page=super::workspace_ui::Page::Devices;}
        if self.workspace.route.is_device_list() {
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
        let was_open = self.stream_menu.owns_input(self.fullscreen) || self.displays.menu_open || self.stream_center.expanded();
        let mut controls = self.stream_controls(ctx);
        self.handle_stream_file_drop(ctx);
        let transfers = self.paint_transfer_hud(ctx);
        if let Some(card) = transfers { controls.push(card); }
        if self.active_session && !self.controller.closing() && !self.mouse_captured {
            if let Some(handle) = self.controller.as_ref() {
                let peer_alias = self
                    .stream_target
                    .as_ref()
                    .map(|t| t.alias.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(uu_i18n::text("远端设备"))
                    .to_owned();
                let control_open = handle
                    .stats
                    .control_open
                    .load(std::sync::atomic::Ordering::Acquire)
                    != 0;
                if let Some(chat_rect) =
                    self.stream_chat
                        .show(ctx, &handle.stats.chat, &peer_alias, control_open)
                {
                    controls.push(chat_rect);
                }
            }
        }
        let center_visible = self.stream_center.expanded();
        if self.active_session && !self.controller.closing() && !self.mouse_captured
            && !self.stream_menu.open && !self.displays.menu_open
            && (center_visible || (!self.local_dialog_open() && self.textures.contains_key(&self.selected_track))) {
            if let Some(handle) = self.controller.as_ref() {
                if let Some(bounds) = self.stream_center.show(ctx, self.instance_id, &handle.stats, transfers) {
                    controls.push(bounds);
                }
            }
        }
        if center_visible != self.stream_center.expanded() {
            self.release_all_keys();
            self.release_pointer_capture(ctx);
            self.update_keyboard_capture(ctx);
            controls.push(ctx.screen_rect());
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
                let enhance_answer = self
                    .controller
                    .as_ref()
                    .and_then(|h| *h.stats.native_enhance_response.lock().unwrap());
                let stream_is_hdr = self
                    .controller
                    .as_ref()
                    .is_some_and(|h| h.stats.native_hdr_response.lock().unwrap().is_some());
                let client_hdr_output =
                    eframe::glow_presentation::available_color_for(ctx, ctx.viewport_id())
                        .is_some_and(|c| c.hdr);
                let client_plan = uu_core::video_enhance::resolve_client_plan(
                    &self.preferences.video_enhance,
                    enhance_answer.as_ref(),
                    client_hdr_output,
                    stream_is_hdr,
                );
                if client_plan.sr_active || client_plan.frame_gen_active {
                    crate::ai_models_ui::ensure_synced(
                        &client_plan.sr_model_file,
                        &client_plan.vfi_model_file,
                    );
                }
                texture.set_enhance_plan(ctx, client_plan);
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
                    let relative_wait=self.relative_pointer()&&!self.mouse_captured;
                    gates.set(Gate::RelativeNotCaptured,relative_wait);
                    trace.pointer(events,self.relative_pointer(),pointer_allowed&&!relative_wait,gates);
                }
                if pointer_allowed {
                    if self.relative_pointer() {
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
                let local_cursor=self.collaboration != super::Collaboration::Off || self.preferences.cursor_mode.local_visible(remote_available);
                if self.collaboration == super::Collaboration::On && !controls_active && pointer_allowed {
                    if let Some(point) = pointer.filter(|p| draw.contains(*p)) {
                        // Match the host's blue secondary pointer without waiting
                        // for another frame or changing the user's cursor defaults.
                        ctx.set_cursor_icon(egui::CursorIcon::None);
                        let at = |x, y| point + egui::vec2(x, y);
                        let fill = C::from_rgb(23, 114, 229);
                        let points = [point, at(20., 12.), at(10., 14.), at(6., 23.)];
                        for triangle in [[0,1,2], [0,2,3]] {
                            ui.painter().add(egui::Shape::convex_polygon(
                                triangle.map(|i| points[i]).to_vec(), fill, egui::Stroke::NONE,
                            ));
                        }
                        ui.painter().add(egui::Shape::closed_line(points.to_vec(), egui::Stroke::new(1.5,C::WHITE)));
                    }
                }
                if !local_cursor && !controls_active && pointer.is_some_and(|p|draw.contains(p)) {ctx.set_cursor_icon(egui::CursorIcon::None);}
                if !self.uses_engine_controls() && local_cursor && !self.relative_pointer() && !controls_active {
                    let revision=self.cursor.revision();
                    let shape=self.controller.as_ref().and_then(|h|h.stats.cursor.lock().unwrap().as_ref().filter(|(r,_)|*r!=revision).cloned());
                    self.cursor.paint(ctx,shape,pointer,draw,input_screen,self.platform.cursor_size(ctx));
                }
            }else{
                messages.extend(self.pointer.release_all(self.input_screen(self.selected_track)).into_iter().map(super::input::PointerAction::Input));
                if let Some(trace)=input_trace.as_deref_mut() {trace.skip(self.relative_pointer(),super::input_trace::Gate::NoVideo);}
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
            let control_health = self.controller.as_ref().map(|h| *h.stats.control_health.lock().unwrap()).unwrap_or_default();
            let text = if control_health == uu_core::media::ControlHealth::Renewing {
                uu_i18n::text("正在恢复当前显示器的控制连接…")
            } else if control_health == uu_core::media::ControlHealth::Stalled {
                uu_i18n::text("控制通道未响应，请重新连接当前显示器。")
            } else if self.collaboration == super::Collaboration::Failed {
                uu_i18n::text("独立鼠标不可用，已暂停此路键鼠。关闭同屏协作可恢复普通控制。")
            } else if !self.displays.notice.is_empty() {
                self.displays.notice.as_str()
            } else { self.native_ui.feedback.text() };
            if chosen.is_some() && !text.is_empty() {
                let notice=Rect::from_center_size(rect.center_top()+egui::vec2(0.0,38.0),egui::vec2((rect.width()-40.0).clamp(1.0,480.0),44.0));
                ui.painter().rect_filled(notice,6.0,C::from_black_alpha(160));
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

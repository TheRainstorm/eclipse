//! Bidirectional real-time message box (Msg) for both Controller (stream overlay)
//! and Host (always-on-top desktop chat window).
use crate::theme;
use crate::ui::{icon, icon_button, Icon};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Stroke, Vec2};
use std::time::{Duration, Instant};
use uu_core::chat::{ChatMessage, ChatTarget};

const CHAT_WIDTH: f32 = 348.0;
const CHAT_HEIGHT: f32 = 420.0;

const CLIENT_QUICK_REPLIES: &[&str] = &[
    "请点一下屏幕上的确认弹窗",
    "弄好了，你试试看",
    "稍等一下，我在看配置",
    "收到",
];

const HOST_QUICK_REPLIES: &[&str] = &[
    "好的，已经点了",
    "看到了，继续吧",
    "稍等一下",
    "没问题，谢谢！",
];

fn format_clock_ms(ts_ms: u64) -> String {
    if ts_ms == 0 {
        return String::new();
    }
    let Ok(utc) = time::OffsetDateTime::from_unix_timestamp((ts_ms / 1000) as i64) else {
        return String::new();
    };
    let offset = time::UtcOffset::current_local_offset()
        .unwrap_or_else(|_| time::UtcOffset::from_hms(8, 0, 0).unwrap_or(time::UtcOffset::UTC));
    let local = utc.to_offset(offset);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

struct ChatBodyOutcome {
    send_text: Option<String>,
    clear: bool,
    input_focused: bool,
}

fn render_chat_body(
    ui: &mut egui::Ui,
    id_salt: &str,
    messages: &[ChatMessage],
    is_host_view: bool,
    connected: bool,
    peer_label: &str,
    draft: &mut String,
    error: Option<&str>,
    quick_replies: &[&str],
) -> ChatBodyOutcome {
    let p = theme::palette(ui.visuals());
    let mut outcome = ChatBodyOutcome {
        send_text: None,
        clear: false,
        input_focused: false,
    };

    // Subtle status strip
    ui.horizontal(|ui| {
        let dot_color = if connected { p.success } else { p.warning };
        let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
        ui.painter().circle_filled(dot_rect.center(), 3.5, dot_color);
        let status = if connected {
            uu_i18n::format!("与「{peer_label}」实时连通")
        } else {
            uu_i18n::text("等待对端连接就绪…").to_owned()
        };
        ui.add(
            egui::Label::new(RichText::new(status).size(11.5).color(p.muted)).truncate(),
        );
        if !messages.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clear_btn = ui
                    .add(
                        egui::Button::new(RichText::new(uu_i18n::text("清空")).size(11.0).color(p.muted))
                            .frame(false),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if clear_btn.clicked() {
                    outcome.clear = true;
                }
            });
        }
    });
    ui.add_space(6.0);

    // Reserve bottom space for quick chips + composer
    let bottom_reserve = if error.is_some() { 118.0 } else { 98.0 };
    let list_height = (ui.available_height() - bottom_reserve).clamp(110.0, 420.0);

    egui::Frame::none()
        .fill(p.base.linear_multiply(0.75))
        .rounding(10.0)
        .stroke(Stroke::new(1.0, p.border))
        .inner_margin(egui::Margin::symmetric(8.0, 8.0))
        .show(ui, |ui| {
            ui.set_min_height(list_height);
            ui.set_max_height(list_height);
            egui::ScrollArea::vertical()
                .id_salt((id_salt, "messages"))
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if messages.is_empty() {
                        ui.add_space(28.0);
                        ui.vertical_centered(|ui| {
                            let (icon_rect, _) =
                                ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
                            icon(ui.painter(), icon_rect, Icon::Chat, p.muted);
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(uu_i18n::text("实时消息通道已就绪"))
                                    .font(theme::bold_font(ui, 13.0))
                                    .color(p.text),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(uu_i18n::text(
                                    "远程协助时可直接在这里互相发消息，对方软件会自动弹出提醒。",
                                ))
                                .size(11.5)
                                .color(p.muted),
                            );
                        });
                    } else {
                        let max_bubble_w = (ui.available_width() - 44.0).max(120.0);
                        for msg in messages {
                            let mine = msg.from_host == is_host_view;
                            let time_str = format_clock_ms(msg.timestamp_ms);
                            let sender = if mine {
                                uu_i18n::text("我").to_owned()
                            } else if !msg.peer_name.is_empty() {
                                msg.peer_name.clone()
                            } else {
                                peer_label.to_owned()
                            };
                            let align = if mine {
                                egui::Layout::right_to_left(egui::Align::Min)
                            } else {
                                egui::Layout::left_to_right(egui::Align::Min)
                            };
                            ui.with_layout(align, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_max_width(max_bubble_w);
                                    let meta_align = if mine {
                                        egui::Layout::right_to_left(egui::Align::Center)
                                    } else {
                                        egui::Layout::left_to_right(egui::Align::Center)
                                    };
                                    ui.with_layout(meta_align, |ui| {
                                        let meta = if time_str.is_empty() {
                                            sender
                                        } else {
                                            format!("{sender} · {time_str}")
                                        };
                                        ui.label(RichText::new(meta).size(10.5).color(p.muted));
                                    });
                                    let (bg, fg, stroke) = if mine {
                                        (p.primary, p.primary_text, Stroke::NONE)
                                    } else {
                                        (p.card, p.text, Stroke::new(1.0, p.border))
                                    };
                                    egui::Frame::none()
                                        .fill(bg)
                                        .stroke(stroke)
                                        .rounding(egui::Rounding {
                                            nw: 11.0,
                                            ne: 11.0,
                                            sw: if mine { 11.0 } else { 3.0 },
                                            se: if mine { 3.0 } else { 11.0 },
                                        })
                                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                                        .show(ui, |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&msg.text).size(13.0).color(fg),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                        });
                                });
                            });
                            ui.add_space(7.0);
                        }
                    }
                });
        });

    ui.add_space(6.0);

    // Quick-reply chips row (scrollable horizontally, 1-click send)
    egui::ScrollArea::horizontal()
        .id_salt((id_salt, "quick-chips"))
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                for &chip in quick_replies {
                    let resp = ui
                        .add_enabled(
                            connected,
                            egui::Button::new(RichText::new(uu_i18n::text(chip)).size(11.0).color(p.text))
                                .fill(p.tint)
                                .stroke(Stroke::new(1.0, p.border))
                                .rounding(12.0),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if resp.clicked() {
                        outcome.send_text = Some(uu_i18n::text(chip).to_owned());
                    }
                }
            });
        });

    if let Some(err) = error {
        ui.add_space(3.0);
        ui.add(egui::Label::new(RichText::new(err).size(11.5).color(p.warning)).wrap());
    }

    ui.add_space(6.0);

    // Composer row: rounded TextEdit + Send button
    ui.horizontal(|ui| {
        let send_w = 56.0;
        let input_w = (ui.available_width() - send_w - ui.spacing().item_spacing.x).max(80.0);
        let edit_resp = ui.add_sized(
            [input_w, 32.0],
            egui::TextEdit::singleline(draft)
                .id_source((id_salt, "input"))
                .hint_text(uu_i18n::text("输入消息，按 Enter 发送…"))
                .margin(egui::Margin::symmetric(10.0, 6.0)),
        );
        outcome.input_focused = edit_resp.has_focus();
        let enter_send = edit_resp.lost_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
        let can_send = connected && !draft.trim().is_empty();
        let send_clicked = ui
            .add_enabled(
                can_send,
                egui::Button::new(
                    RichText::new(uu_i18n::text("发送"))
                        .font(theme::bold_font(ui, 12.5))
                        .color(if can_send { p.primary_text } else { p.muted }),
                )
                .fill(if can_send { p.primary } else { p.card })
                .stroke(Stroke::new(1.0, if can_send { p.primary } else { p.border }))
                .rounding(8.0)
                .min_size(egui::vec2(send_w, 32.0)),
            )
            .clicked();
        if (enter_send || send_clicked) && can_send {
            outcome.send_text = Some(std::mem::take(draft));
            edit_resp.request_focus();
            outcome.input_focused = true;
        }
    });

    outcome
}

/// Client-side floating Msg box rendered inside the active stream viewport.
#[derive(Default)]
pub(super) struct StreamChatUi {
    pub open: bool,
    draft: String,
    error: Option<String>,
    keyboard_owned: bool,
    position: Option<Pos2>,
    last_toast_id: u64,
    toast_text: String,
    toast_until: Option<Instant>,
}

impl StreamChatUi {
    pub(super) fn keyboard_owned(&self) -> bool {
        self.open && self.keyboard_owned
    }

    pub(super) fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.toast_until = None;
            self.error = None;
        } else {
            self.keyboard_owned = false;
        }
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.keyboard_owned = false;
    }

    /// Paints either the open chat panel or an unobtrusive incoming-message toast pill.
    /// Returns the screen rectangle owned by this widget so stream pointer input avoids it.
    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        chat: &uu_core::chat::Client,
        peer_alias: &str,
        control_open: bool,
    ) -> Option<Rect> {
        let p = theme::palette(&ctx.style().visuals);
        let screen = ctx.screen_rect();

        // Check for newly arrived host messages to trigger a toast pill when collapsed.
        if let Some(latest) = chat.latest_incoming() {
            if latest.id != self.last_toast_id && latest.id > 0 {
                self.last_toast_id = latest.id;
                if !self.open {
                    self.toast_text = latest.text;
                    self.toast_until = Some(Instant::now() + Duration::from_secs(8));
                }
            }
        }

        if !self.open {
            self.keyboard_owned = false;
            let until = self.toast_until?;
            let now = Instant::now();
            if now >= until {
                self.toast_until = None;
                return None;
            }
            ctx.request_repaint_after(until.saturating_duration_since(now).min(Duration::from_millis(500)));
            let toast_w = 300.0_f32.min((screen.width() - 28.0).max(160.0));
            let pos = egui::pos2(screen.right() - toast_w - 16.0, screen.bottom() - 68.0);
            let resp = egui::Area::new(egui::Id::new("stream-chat-toast"))
                .order(egui::Order::Foreground)
                .fixed_pos(pos)
                .constrain_to(screen.shrink(8.0))
                .show(ctx, |ui| {
                    let frame = egui::Frame::none()
                        .fill(p.overlay)
                        .stroke(Stroke::new(1.2, p.accent))
                        .rounding(12.0)
                        .shadow(egui::epaint::Shadow {
                            offset: egui::vec2(0.0, 4.0),
                            blur: 14.0,
                            spread: 0.0,
                            color: Color32::from_black_alpha(70),
                        })
                        .inner_margin(egui::Margin::symmetric(12.0, 9.0));
                    frame
                        .show(ui, |ui| {
                            ui.set_width(toast_w - 24.0);
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                                icon(ui.painter(), ir, Icon::Chat, p.accent);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(uu_i18n::format!("来自 {peer_alias} 的新消息"))
                                            .font(theme::bold_font(ui, 12.0))
                                            .color(p.accent),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&self.toast_text).size(12.5).color(p.text),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                        })
                        .response
                });
            let click_resp = ctx.input(|i| {
                i.pointer.primary_clicked()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|pt| resp.response.rect.contains(pt))
            });
            if click_resp {
                self.open = true;
                self.toast_until = None;
                chat.mark_read();
                ctx.request_repaint();
            }
            return Some(resp.response.rect);
        }

        // Open floating chat card inside the stream viewport
        chat.mark_read();
        let panel_w = CHAT_WIDTH.min((screen.width() - 24.0).max(260.0));
        let panel_h = CHAT_HEIGHT.min((screen.height() - 60.0).max(260.0));
        let default_pos = egui::pos2(
            (screen.right() - panel_w - 18.0).max(screen.left() + 8.0),
            (screen.bottom() - panel_h - 18.0).max(screen.top() + 44.0),
        );
        let origin = self.position.get_or_insert(default_pos);
        origin.x = origin.x.clamp(screen.left() + 6.0, (screen.right() - panel_w - 6.0).max(screen.left() + 6.0));
        origin.y = origin.y.clamp(screen.top() + 36.0, (screen.bottom() - panel_h - 6.0).max(screen.top() + 36.0));

        let messages = chat.snapshot();
        let connected = control_open;
        let mut close_now = false;
        let mut drag_delta = Vec2::ZERO;
        let mut body_out = ChatBodyOutcome {
            send_text: None,
            clear: false,
            input_focused: false,
        };

        let area = egui::Area::new(egui::Id::new("stream-chat-panel"))
            .order(egui::Order::Foreground)
            .fixed_pos(*origin)
            .constrain_to(screen.shrink(6.0))
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(p.overlay)
                    .stroke(Stroke::new(1.0, p.border))
                    .rounding(14.0)
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 8.0),
                        blur: 22.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(95),
                    })
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 24.0);
                        ui.set_min_height(panel_h - 20.0);
                        ui.set_max_height(panel_h - 20.0);

                        // Draggable header
                        ui.horizontal(|ui| {
                            let (ir, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                            icon(ui.painter(), ir, Icon::Chat, p.accent);
                            let drag_w = (ui.available_width() - 36.0).max(40.0);
                            let title = ui.add_sized(
                                egui::vec2(drag_w, 26.0),
                                egui::Label::new(
                                    RichText::new(uu_i18n::format!("消息 · {peer_alias}"))
                                        .font(theme::bold_font(ui, 13.5))
                                        .color(p.text),
                                )
                                .truncate()
                                .sense(egui::Sense::drag()),
                            );
                            if title.dragged() {
                                drag_delta = title.drag_delta();
                                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if icon_button(ui, Icon::Close, uu_i18n::text("关闭消息框")).clicked() {
                                    close_now = true;
                                }
                            });
                        });
                        ui.add_space(4.0);

                        body_out = render_chat_body(
                            ui,
                            "stream-chat",
                            &messages,
                            false,
                            connected,
                            peer_alias,
                            &mut self.draft,
                            self.error.as_deref(),
                            CLIENT_QUICK_REPLIES,
                        );
                    });
            });

        if drag_delta != Vec2::ZERO {
            if let Some(pos) = &mut self.position {
                *pos += drag_delta;
            }
        }
        if body_out.clear {
            chat.clear();
            self.error = None;
        }
        if let Some(text) = body_out.send_text {
            match chat.send(&text) {
                Ok(_) => self.error = None,
                Err(err) => self.error = Some(err.to_string()),
            }
        }
        self.keyboard_owned = body_out.input_focused;
        if close_now
            || (body_out.input_focused && ctx.input(|i| i.key_pressed(egui::Key::Escape)))
        {
            self.close();
        }
        Some(area.response.rect)
    }
}

/// Host-side always-on-top floating Msg window so the person being assisted
/// immediately sees incoming messages and can reply even when Eclipse is in tray.
#[derive(Default)]
pub(super) struct HostChatUi {
    open: bool,
    focus: bool,
    seen_client_id: u64,
    initialized: bool,
    draft: String,
    selected_session: Option<String>,
    local_error: Option<String>,
}

pub(super) enum HostChatAction {
    Send { session: Option<String>, text: String },
    Clear,
}

impl HostChatUi {
    pub(super) fn open(&mut self) {
        self.open = true;
        self.focus = true;
        self.local_error = None;
    }

    pub(super) fn set_error(&mut self, error: Option<String>) {
        self.local_error = error;
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        messages: Vec<ChatMessage>,
        latest_client_id: u64,
        targets: Vec<ChatTarget>,
        remote_error: Option<String>,
    ) -> Option<HostChatAction> {
        if !self.initialized {
            self.initialized = true;
            // On first frame, sync seen_client_id to existing messages if any arrived before GUI opened;
            // if a message already exists and targets are live, open immediately!
            if latest_client_id > 0 && !targets.is_empty() {
                self.seen_client_id = latest_client_id;
                self.open = true;
                self.focus = true;
            }
        } else if latest_client_id > self.seen_client_id {
            self.seen_client_id = latest_client_id;
            self.open = true;
            self.focus = true;
            // Auto-select the session that just messaged us
            if let Some(last_client) = messages.iter().rev().find(|m| !m.from_host) {
                if !last_client.session_id.is_empty() {
                    self.selected_session = Some(last_client.session_id.clone());
                }
            }
        }

        // Keep periodic polling awake while any remote target is connected.
        if !targets.is_empty() || self.open {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if !self.open {
            return None;
        }

        // Resolve valid target selection
        if let Some(sel) = &self.selected_session {
            if !targets.iter().any(|t| &t.session_id == sel) {
                self.selected_session = targets.first().map(|t| t.session_id.clone());
            }
        } else {
            self.selected_session = targets.first().map(|t| t.session_id.clone());
        }

        let peer_label = self
            .selected_session
            .as_deref()
            .and_then(|sid| targets.iter().find(|t| t.session_id == sid))
            .map(|t| t.peer_name.clone())
            .or_else(|| {
                messages
                    .iter()
                    .rev()
                    .find(|m| !m.peer_name.is_empty())
                    .map(|m| m.peer_name.clone())
            })
            .unwrap_or_else(|| uu_i18n::text("远端控制端").to_owned());

        let id = egui::ViewportId::from_hash_of("host-chat-window");
        let builder = egui::ViewportBuilder::default()
            .with_title(uu_i18n::text("实时消息 · Eclipse"))
            .with_inner_size([368.0, 446.0])
            .with_min_inner_size([300.0, 320.0])
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(true)
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            .with_active(true);

        if std::mem::take(&mut self.focus) {
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
        }

        let mut close_now = false;
        let mut send_req: Option<String> = None;
        let mut clear_req = false;

        ctx.show_viewport_immediate(id, builder, |ctx, _| {
            crate::window::resize_border(ctx, false);
            let p = theme::palette(&ctx.style().visuals);
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(p.base)
                        .stroke(Stroke::new(1.2, p.accent.linear_multiply(0.75)))
                        .rounding(14.0)
                        .inner_margin(12.0),
                )
                .show(ctx, |ui| {
                    // Draggable title bar
                    ui.horizontal(|ui| {
                        let (ir, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                        icon(ui.painter(), ir, Icon::Chat, p.accent);
                        let title = ui.add_sized(
                            egui::vec2((ui.available_width() - 36.0).max(40.0), 28.0),
                            egui::Label::new(
                                RichText::new(uu_i18n::text("实时消息 · Eclipse"))
                                    .font(theme::bold_font(ui, 14.0))
                                    .color(p.text),
                            )
                            .truncate()
                            .sense(egui::Sense::drag()),
                        );
                        if title.drag_started() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if icon_button(ui, Icon::Close, uu_i18n::text("关闭消息窗口")).clicked() {
                                close_now = true;
                            }
                        });
                    });

                    // Multi-client recipient selector (only shown if >=2 remote peers connected)
                    if targets.len() > 1 {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(uu_i18n::text("发送给")).size(12.0).color(p.muted));
                            egui::ComboBox::from_id_salt("host-chat-target")
                                .selected_text(&peer_label)
                                .show_ui(ui, |ui| {
                                    for t in &targets {
                                        crate::theme::selectable_value(
                                            ui,
                                            &mut self.selected_session,
                                            Some(t.session_id.clone()),
                                            &t.peer_name,
                                        );
                                    }
                                });
                        });
                    }
                    ui.add_space(4.0);

                    let err = self.local_error.as_deref().or(remote_error.as_deref());
                    let out = render_chat_body(
                        ui,
                        "host-chat",
                        &messages,
                        true,
                        !targets.is_empty(),
                        &peer_label,
                        &mut self.draft,
                        err,
                        HOST_QUICK_REPLIES,
                    );
                    send_req = out.send_text;
                    clear_req = out.clear;
                });

            if ctx.input(|i| i.viewport().close_requested()) {
                close_now = true;
            }
        });

        let mut action = None;
        if clear_req {
            self.local_error = None;
            action = Some(HostChatAction::Clear);
        } else if let Some(text) = send_req {
            action = Some(HostChatAction::Send {
                session: self.selected_session.clone(),
                text,
            });
        }
        if close_now {
            self.open = false;
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
        action
    }
}

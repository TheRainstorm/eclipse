//! The remote center lives inside its own stream viewport. No launcher, OS
//! hotkey, mouse-monitor lookup or cross-session command routing is involved.
use super::{floating, panel, Action, Summary};
use crate::theme;
use eframe::egui::{self, vec2, Pos2, Rect, Vec2};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use uu_core::host_admin::{
    center::{Command, Receiver, View},
    Client, Request,
};
use uu_i18n::text;
use uu_plugin_sdk::ui::{icon_button, Icon};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum Visibility {
    #[default]
    Ball,
    Panel,
    Hidden,
}

struct Pending {
    result: Receiver,
    started: Instant,
    inspect: bool,
    picker: bool,
}

#[derive(Default)]
pub(crate) struct Stream {
    visibility: Visibility,
    owner: u64,
    epoch: Option<u64>,
    // Normalized in the available space, so resizing or reattaching a tab
    // always leaves its controls reachable.
    position: Option<Vec2>,
    panel_position: Option<Vec2>,
    view: Option<View>,
    pending: Option<Pending>,
    queued: Option<Command>,
    next_poll: Option<Instant>,
    notice: Option<String>,
}

fn command(action: Action) -> Option<Command> {
    Some(match action {
        Action::Request(Request::ClientInput {
            session,
            device,
            enabled,
        }) => Command::Input {
            session,
            device,
            enabled,
        },
        Action::Request(Request::DisconnectClient { session }) => Command::Disconnect { session },
        Action::Request(Request::Collaboration { session, enabled }) => {
            Command::Collaboration { session, enabled }
        }
        Action::Request(Request::AllViewOnly) => Command::AllViewOnly,
        Action::Request(Request::SetHostInput { policy }) => Command::GameRoom {
            enabled: policy.game_room,
        },
        Action::ChooseFiles { session } => Command::Pick {
            session,
            folder: false,
        },
        Action::ChooseFolder { session } => Command::Pick {
            session,
            folder: true,
        },
        Action::Request(_) => return None,
    })
}

fn anchor(area: Rect, size: Vec2, placement: Vec2) -> Pos2 {
    area.min + (area.size() - size).max(Vec2::ZERO) * placement.clamp(Vec2::ZERO, Vec2::splat(1.))
}

fn moved(area: Rect, rect: Rect, delta: Vec2) -> Vec2 {
    ((rect.min + delta - area.min) / (area.size() - rect.size()).max(Vec2::splat(1.)))
        .clamp(Vec2::ZERO, Vec2::splat(1.))
}

impl Stream {
    pub fn with_visible(visible: bool) -> Self {
        Self {
            visibility: if visible {
                Visibility::Ball
            } else {
                Visibility::Hidden
            },
            ..Self::default()
        }
    }

    pub fn set_visible(&mut self, visible: bool) {
        if visible {
            if self.visibility == Visibility::Hidden {
                self.visibility = Visibility::Ball;
            }
        } else {
            self.fold();
            self.visibility = Visibility::Hidden;
        }
    }

    pub fn expanded(&self) -> bool {
        self.visibility == Visibility::Panel
    }

    pub fn open(&mut self) {
        self.visibility = Visibility::Panel;
        self.next_poll = None;
        self.notice = None;
    }
    pub fn fold(&mut self) {
        if self.expanded() {
            self.visibility = Visibility::Ball;
        }
        self.pending = None;
        self.queued = None;
        self.view = None;
        self.notice = None;
    }
    pub fn toggle(&mut self) {
        if self.expanded() {
            self.fold();
        } else {
            self.open();
        }
    }

    fn poll(&mut self, ctx: &egui::Context, client: &Client) {
        if !client.center.supported() || !client.available.load(Ordering::Acquire) {
            self.pending = None;
            self.queued = None;
            self.view = None;
            return;
        }
        if let Some(job) = &mut self.pending {
            let reply = match job.result.try_recv() {
                Ok(result) => result,
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    if job.started.elapsed() < Duration::from_secs(6) =>
                {
                    ctx.request_repaint_after(Duration::from_millis(60));
                    return;
                }
                Err(_) => Err(text("会话中心未收到回执，请核对远端状态").into()),
            };
            let picker = job.picker;
            let inspect = job.inspect;
            self.pending = None;
            match reply {
                Ok(view) => {
                    if picker {
                        self.fold();
                        ctx.request_repaint();
                        return;
                    }
                    if !inspect || self.view.is_none() {
                        self.notice = None;
                    }
                    if !view.can_manage {
                        self.queued = None;
                    }
                    self.view = Some(view);
                }
                Err(message) => {
                    self.queued = None;
                    self.notice = Some(message);
                    if inspect {
                        self.view = None;
                    }
                }
            }
            self.next_poll = Some(Instant::now() + Duration::from_millis(900));
        }
        let next = self.queued.take().or_else(|| {
            self.next_poll
                .is_none_or(|at| Instant::now() >= at)
                .then_some(Command::Inspect)
        });
        if let Some(action) = next {
            let inspect = matches!(action, Command::Inspect);
            let picker = matches!(action, Command::Pick { .. });
            match client.request_center(action) {
                Ok(result) => {
                    self.pending = Some(Pending {
                        result,
                        started: Instant::now(),
                        inspect,
                        picker,
                    });
                    ctx.request_repaint_after(Duration::from_millis(60));
                }
                Err(error) => {
                    self.notice = Some(error.to_string());
                    self.next_poll = Some(Instant::now() + Duration::from_secs(1));
                }
            }
        } else if let Some(at) = self.next_poll {
            ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));
        }
    }

    fn paint_ball(&mut self, ctx: &egui::Context, area: Rect, avoid: Option<Rect>) -> Rect {
        let size = Vec2::splat(floating::BALL);
        let mut pos = anchor(area, size, self.position.unwrap_or(vec2(1., 0.68)));
        if let Some(hud) = avoid
            .filter(|r| self.position.is_none() && r.intersects(Rect::from_min_size(pos, size)))
        {
            pos.y = (hud.top() - size.y - 5.).max(area.top());
        }
        let response = egui::Area::new(egui::Id::new((
            "stream-session-ball",
            ctx.viewport_id(),
            self.owner,
        )))
        .fixed_pos(pos)
        .order(egui::Order::Foreground)
        .movable(false)
        .show(ctx, |ui| floating::ball(ui, Summary::default()))
        .inner;
        if response.clicked() {
            self.open();
            ctx.request_repaint();
        }
        if response.dragged() || response.drag_stopped() {
            self.position = Some(moved(area, response.rect, response.drag_delta()));
            return ctx.screen_rect();
        }
        response.on_hover_text(text("远端会话中心")).rect
    }

    fn paint_panel(&mut self, ctx: &egui::Context, area: Rect) -> Rect {
        let id = egui::Id::new(("stream-session-panel", ctx.viewport_id(), self.owner));
        let size = area.size().min(vec2(420., 488.)).max(Vec2::splat(1.));
        let pos = anchor(
            area,
            size,
            self.panel_position
                .or(self.position)
                .unwrap_or(vec2(1., 0.68)),
        );
        let p = *theme::palette(&ctx.style().visuals);
        let mut fold = false;
        let mut hide = false;
        let mut drag = Vec2::ZERO;
        let response = egui::Area::new(id)
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(p.base)
                    .stroke(egui::Stroke::new(1., p.border))
                    .rounding(13.)
                    .inner_margin(12.)
                    .show(ui, |ui| {
                        ui.set_width((size.x - 26.).max(1.));
                        ui.set_max_height((size.y - 26.).max(1.));
                        ui.horizontal(|ui| {
                            let title = match self.view.as_ref() {
                                Some(view) => uu_i18n::format!(
                                    "远端会话中心 · {} 台设备",
                                    Summary::from(&view.center).devices
                                ),
                                None => text("远端会话中心").to_owned(),
                            };
                            let header = ui.add_sized(
                                vec2((ui.available_width() - 88.).max(1.), 32.),
                                egui::Label::new(
                                    egui::RichText::new(title).font(theme::bold_font(ui, 16.)),
                                )
                                .truncate()
                                .sense(egui::Sense::drag()),
                            );
                            if header.dragged() {
                                drag = header.drag_delta();
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    hide =
                                        icon_button(ui, Icon::Close, text("关闭悬浮球")).clicked();
                                    fold =
                                        icon_button(ui, Icon::Min, text("收起为悬浮球")).clicked();
                                },
                            );
                        });
                        ui.add_space(4.);
                        egui::ScrollArea::vertical()
                            .id_salt("remote-session-rows")
                            .max_height((size.y - 72.).max(32.))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                if let Some(message) = &self.notice {
                                    ui.colored_label(p.warning, message);
                                }
                                if let Some(view) = &self.view {
                                    if !view.can_manage {
                                        ui.weak(text("仅查看当前客户端，管理权限由被控端授予。"));
                                    }
                                    let idle =
                                        self.pending.as_ref().is_none_or(|pending| pending.inspect)
                                            && self.queued.is_none();
                                    let actions = ui
                                        .add_enabled_ui(idle, |ui| {
                                            panel::render(
                                                ui,
                                                &view.center,
                                                false,
                                                view.can_manage,
                                                view.can_send,
                                            )
                                        })
                                        .inner;
                                    if let Some(action) = actions.into_iter().find_map(command) {
                                        self.queued = Some(action);
                                        ctx.request_repaint();
                                    }
                                } else if self.notice.is_none() {
                                    ui.spinner();
                                    ui.weak(text("正在读取远端会话…"));
                                }
                            });
                    });
            })
            .response;
        if drag != Vec2::ZERO {
            self.panel_position = Some(moved(area, Rect::from_min_size(pos, size), drag));
        }
        if hide || fold || crate::ui::back::take(ctx, Some(id)) {
            self.fold();
            if hide {
                self.visibility = Visibility::Hidden;
            }
            ctx.memory_mut(|m| m.close_popup());
            ctx.request_repaint();
        }
        response.rect
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        owner: u64,
        stats: &uu_core::media::MediaStats,
        avoid: Option<Rect>,
    ) -> Option<Rect> {
        self.owner = owner;
        let epoch = stats.native_media_epoch.load(Ordering::Acquire);
        if self.epoch.replace(epoch).is_some_and(|old| old != epoch) {
            self.fold();
        }
        if self.expanded() {
            let client = &stats.host_admin;
            if !client.center.supported() || !client.available.load(Ordering::Acquire) {
                self.next_poll = None;
                self.notice = Some(text("远端尚未提供会话中心，请确认已更新被控端。").into());
                ctx.request_repaint_after(Duration::from_millis(500));
            } else if self.pending.is_none() && self.view.is_none() && self.next_poll.is_none() {
                self.notice = None;
            }
            self.poll(ctx, client);
        }
        let area = ctx.available_rect().shrink(8.);
        match self.visibility {
            Visibility::Hidden => None,
            Visibility::Ball => Some(self.paint_ball(ctx, area, avoid)),
            Visibility::Panel => Some(self.paint_panel(ctx, area)),
        }
    }
}

#[cfg(test)]
impl Stream {
    pub(crate) fn preview(&mut self, ctx: &egui::Context, expanded: bool) -> Rect {
        let area = ctx.available_rect().shrink(8.);
        if expanded {
            self.view = Some(View {
                center: super::fixture(),
                can_manage: true,
                can_send: true,
            });
            self.paint_panel(ctx, area)
        } else {
            self.paint_ball(ctx, area, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::media::MediaStats;

    #[test]
    fn opens_in_its_own_viewport_and_drops_work_on_media_change() {
        let mut current = Stream::default();
        let other = Stream::default();
        let stats = MediaStats::default();
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1024., 740.));
        let draw = |center: &mut Stream, events| {
            let mut rect = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    focused: true,
                    ..Default::default()
                },
                |ctx| {
                    rect = center.show(ctx, 11, &stats, None);
                },
            );
            rect.unwrap()
        };
        draw(&mut current, vec![]);
        let ball = draw(&mut current, vec![]);
        assert!(screen.contains_rect(ball));
        assert!(ball.center().x > 900. && ball.center().y > 400. && ball.center().y < 560.);
        let pos = ball.center();
        let click = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        draw(
            &mut current,
            vec![egui::Event::PointerMoved(pos), click(true)],
        );
        draw(&mut current, vec![click(false)]);
        assert!(current.expanded() && !other.expanded());
        let panel = draw(&mut current, vec![]);
        assert!(screen.contains_rect(panel), "{panel:?}");
        current.queued = Some(Command::AllViewOnly);
        stats.native_media_epoch.fetch_add(1, Ordering::AcqRel);
        draw(&mut current, vec![]);
        assert!(!current.expanded() && current.queued.is_none());
        current.toggle();
        current.toggle();
        assert_eq!(current.visibility, Visibility::Ball);
        current.visibility = Visibility::Hidden;
        current.toggle();
        assert!(current.expanded());
    }

    #[test]
    fn targets_and_positions_survive_narrow_windows_and_settings_never_forward() {
        for size in [vec2(320., 280.), vec2(480., 400.), vec2(1300., 800.)] {
            let ctx = egui::Context::default();
            let mut center = Stream::default();
            let screen = Rect::from_min_size(Pos2::ZERO, size);
            for _ in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        let rect = center.preview(ctx, true);
                        assert!(screen.expand(1.).contains_rect(rect), "{screen:?} {rect:?}");
                    },
                );
            }
            let pos = anchor(screen, vec2(64., 64.), vec2(10., -7.));
            assert!(screen.contains_rect(Rect::from_min_size(pos, vec2(64., 64.))));
        }
        assert!(
            matches!(command(Action::ChooseFolder{session:"anchor".into()}),
            Some(Command::Pick{session,folder:true}) if session=="anchor")
        );
        assert!(command(Action::Request(Request::LockDesktop)).is_none());
        assert!(matches!(command(Action::Request(Request::Collaboration {
            session: "screen".into(), enabled: true,
        })), Some(Command::Collaboration { session, enabled: true }) if session == "screen"));
        assert!(command(Action::Request(Request::SessionPushFiles {
            session: "a".into(),
            paths: vec![]
        }))
        .is_none());
    }
}

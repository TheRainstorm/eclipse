//! The server owns password rotation. A visible panel owns only its current
//! read, clipboard feedback and the local decision to reveal the password.
use super::{account::runtime, received};
use crate::theme;
use eframe::egui;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use uu_core::{
    device_book::Store,
    internet::{
        account_client::{self, Assistance as Status, AssistanceLifetime},
        assistance_code,
    },
    Config,
};
use uu_i18n::text;
use uu_plugin_sdk::ui::{self as icons, Icon};

#[derive(Default)]
pub(super) struct Assistance {
    selected: String,
    account: String,
    panel: Panel,
}

impl Assistance {
    pub(super) fn finish_frame(&mut self) {
        if !std::mem::take(&mut self.panel.visible) && !self.selected.is_empty() {
            self.panel = Panel::default();
        }
    }

    pub(super) fn dashboard(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        endpoints: &[uu_core::host_runtime::EndpointSnapshot],
        names: &super::Names,
        links: &mut super::browser_link::Links,
    ) {
        use uu_core::{device_internet::EndpointStatus, host_runtime::EndpointIdentity};
        let servers: Vec<_> = endpoints
            .iter()
            .filter_map(|e| {
                let EndpointIdentity::Server { address, .. } = &e.identity else {
                    return None;
                };
                if !matches!(
                    e.status,
                    EndpointStatus::Ready
                        | EndpointStatus::Authenticating
                        | EndpointStatus::Streaming
                ) {
                    return None;
                }
                account_client::device_id(address)?;
                Some((address, super::display_name(names, address)))
            })
            .collect();
        let Some((first, _)) = servers.first() else {
            *self = Self::default();
            return;
        };
        let mut active = servers
            .iter()
            .find(|(address, _)| **address == self.selected)
            .map_or(first.as_str(), |(address, _)| address.as_str());
        theme::card(ui.visuals()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 96.).max(130.);
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 34.),
                    egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.;
                        theme::section_title(ui, text("TURN 服务器"));
                        if servers.len() == 1 {
                            ui.weak(&servers[0].1);
                        } else {
                            for (address, name) in &servers {
                                theme::tab_value(ui, &mut active, address.as_str(), name);
                            }
                        }
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(config.is_some(), theme::secondary_button(text("分享屏幕")))
                        .clicked()
                    {
                        links.open(ui.ctx(), active, super::display_name(names, active));
                    }
                });
            });
            ui.add_space(10.);
            let account = endpoints.iter().find_map(|endpoint| match &endpoint.identity {
                EndpointIdentity::Server { address, .. } if address == active => Some(endpoint.name.as_str()),
                _ => None,
            }).unwrap_or_default();
            if !account.is_empty() && account != active {
                ui.weak(account);
                ui.add_space(6.);
            }
            if self.selected != active || (!self.account.is_empty() && self.account != account) {
                self.selected = active.to_owned();
                self.panel = Panel::default();
            }
            self.account = account.to_owned();
            self.panel.visible = true;
            ui.push_id(active, |ui| self.panel.show(ui, config, active));
        });
        ui.add_space(12.);
    }

    #[cfg(test)]
    pub(crate) fn generated(&mut self, address: &str) {
        self.selected = address.to_owned();
        self.panel = Panel::generated(address);
    }
}

const POLL: Duration = Duration::from_secs(3);
const FEEDBACK: Duration = Duration::from_secs(2);
const MASK: &str = "••••••••";
type Reply = Result<(Status, Instant), String>;

#[derive(Default)]
struct Panel {
    visible: bool,
    revealed: bool,
    pending: Option<mpsc::Receiver<Reply>>,
    refreshed: Option<Instant>,
    status: Option<Status>,
    error: String,
    copied: Option<(Copy, Instant)>,
}

#[derive(Clone, Copy)]
enum Copy {
    Id,
    Password,
    Both,
}

#[derive(Clone, Copy)]
enum Action {
    Copy(Copy),
    Toggle,
    Issue(AssistanceLifetime),
}

fn lifetime_label(mode: AssistanceLifetime) -> String {
    match mode {
        AssistanceLifetime::Once => text("每次远程后").into(),
        AssistanceLifetime::Manual => text("手动").into(),
        AssistanceLifetime::Timed { seconds } if seconds % 3600 == 0 => {
            uu_i18n::format!("{} 小时", seconds / 3600)
        }
        AssistanceLifetime::Timed { seconds } => uu_i18n::format!("{} 分钟", seconds / 60),
    }
}

fn countdown(seconds: Option<u32>) -> String {
    match seconds {
        None => "∞".into(),
        Some(n) if n >= 3600 => format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60),
        Some(n) => format!("{}:{:02}", n / 60, n % 60),
    }
}

impl Panel {
    #[cfg(test)]
    fn generated(address: &str) -> Self {
        let device = account_client::device_id(address).unwrap();
        Self {
            status: Some(Status {
                device: assistance_code::short_id(&device).unwrap(),
                password: Some(zeroize::Zeroizing::new("TEST5928".into())),
                busy: false,
                lifetime: AssistanceLifetime::DEFAULT,
                remaining_seconds: Some(416),
            }),
            ..Default::default()
        }
    }

    fn query(
        &mut self,
        ctx: &egui::Context,
        config: &Config,
        address: &str,
        issue: Option<AssistanceLifetime>,
    ) {
        let config = config.clone();
        let address = address.to_owned();
        let ctx = ctx.clone();
        let (send, result) = mpsc::channel();
        std::thread::spawn(move || {
            let fetch = || -> anyhow::Result<Status> {
                let service = Store::open(config.at("device-trust"))?
                    .read()?
                    .services
                    .into_iter()
                    .find(|s| s.address == address)
                    .ok_or_else(|| anyhow::anyhow!("{}", text("找不到本机的账号网络凭据")))?;
                runtime()?.block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(12),
                        account_client::assist_status(&service, issue),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("{}", text("读取临时密码超时")))?
                })
            };
            let _ = send.send(
                fetch()
                    .map(|s| (s, Instant::now()))
                    .map_err(|e| e.to_string()),
            );
            ctx.request_repaint();
        });
        if issue.is_some() {
            self.forget();
        }
        // A deliberate rotation supersedes any read that is still in flight.
        self.pending = Some(result);
    }

    fn forget(&mut self) {
        self.status = None;
        self.revealed = false;
        self.copied = None;
    }

    fn poll(&mut self) {
        let Some(reply) = received(&self.pending) else {
            return;
        };
        self.pending = None;
        match reply.and_then(|r| r) {
            Ok((result, at)) => {
                if self.status.as_ref().is_none_or(|previous| {
                    previous.password != result.password
                        || previous.device != result.device
                        || previous.lifetime != result.lifetime
                        || previous.busy != result.busy
                }) {
                    self.forget();
                }
                self.refreshed = Some(at);
                self.status = Some(result);
                self.error.clear();
            }
            Err(error) => {
                self.forget();
                self.refreshed = Some(Instant::now());
                self.error = error;
            }
        }
    }

    fn show(&mut self, ui: &mut egui::Ui, config: Option<&Config>, address: &str) {
        let Some(id) =
            account_client::device_id(address).and_then(|v| assistance_code::short_id(&v))
        else {
            return;
        };
        let id = assistance_code::display_id(&id);
        self.poll();
        if !ui.input(|i| i.focused) {
            self.revealed = false;
        }
        let status = self.status.as_ref();
        let elapsed = self.refreshed.map_or(0, |time| time.elapsed().as_secs());
        let remaining = status
            .and_then(|s| s.remaining_seconds)
            .map(|n| u64::from(n).saturating_sub(elapsed) as u32);
        let busy = status.is_some_and(|s| s.busy);
        let password = status
            .filter(|_| !busy && remaining != Some(0))
            .and_then(|s| s.password.as_ref())
            .map(|p| p.as_str());
        if password.is_none() {
            self.revealed = false;
        }
        let info = Values {
            id: &id,
            password,
            revealed: self.revealed,
            busy,
            lifetime: status.map(|s| s.lifetime),
            loading: status.is_none() && self.error.is_empty(),
            remaining,
            copied: self
                .copied
                .filter(|(_, time)| time.elapsed() < FEEDBACK)
                .map(|(kind, _)| kind),
        };
        let mut issue = None;
        match info.draw(ui) {
            Some(Action::Toggle) if password.is_some() => self.revealed = !self.revealed,
            Some(Action::Copy(kind)) => {
                let value = match kind {
                    Copy::Id => Some(id.clone()),
                    Copy::Password => password.map(str::to_owned),
                    Copy::Both => password.map(|p| format!("{id} {p}")),
                };
                if let Some(value) = value {
                    ui.ctx().copy_text(value);
                    self.copied = Some((kind, Instant::now()));
                    ui.ctx().request_repaint_after(FEEDBACK);
                }
            }
            Some(Action::Issue(mode)) if !busy => issue = Some(mode),
            _ => {}
        }
        if !self.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
        }
        if let Some(config) = config {
            let due = self.refreshed.is_none_or(|t| t.elapsed() >= POLL) || remaining == Some(0);
            if issue.is_some() || (self.pending.is_none() && due) {
                self.query(ui.ctx(), config, address, issue);
            }
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    }
}

struct Values<'a> {
    id: &'a str,
    password: Option<&'a str>,
    revealed: bool,
    busy: bool,
    lifetime: Option<AssistanceLifetime>,
    loading: bool,
    remaining: Option<u32>,
    copied: Option<Copy>,
}

// Compact icon faces share the menu affordance and native button focus.
fn icon_button(ui: &mut egui::Ui, icon: Icon, tip: &str) -> egui::Response {
    let r = ui.add(
        egui::Button::new("")
            .frame(false)
            .min_size(egui::Vec2::splat(28.)),
    );
    icons::ghost_background(ui, &r, false);
    let p = theme::palette(ui.visuals());
    icons::icon(
        ui.painter(),
        r.rect,
        icon,
        if r.hovered() || r.has_focus() {
            p.accent
        } else {
            p.muted
        },
    );
    r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), tip));
    #[cfg(test)]
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::new(("assist-icon", tip)), r.rect));
    r.on_hover_text(tip)
}

fn copy_icon(ui: &mut egui::Ui, copied: bool, tip: &str) -> egui::Response {
    let icon = if copied { Icon::SelectAll } else { Icon::Copy };
    icon_button(ui, icon, tip)
}

fn rotation_menu(ui: &mut egui::Ui, current: AssistanceLifetime, action: &mut Option<Action>) {
    let menu = icons::icon_menu(ui, Icon::Refresh, text("更新临时密码"), |ui| {
        theme::compact_menu_style(ui);
        ui.set_width(182.);
        if theme::menu_command(ui, true, text("更新临时密码"), Icon::Refresh, None).clicked()
        {
            *action = Some(Action::Issue(current));
            ui.close_menu();
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.add_space(10.);
            ui.weak(text("更新频率"));
        });
        for mode in AssistanceLifetime::CHOICES {
            if theme::menu_row(ui, current == mode, lifetime_label(mode))
                .on_hover_text(text("切换更新频率会立即更换临时密码。"))
                .clicked()
            {
                if current != mode {
                    *action = Some(Action::Issue(mode));
                }
                ui.close_menu();
            }
        }
    });
    #[cfg(test)]
    ui.ctx()
        .data_mut(|d| d.insert_temp(egui::Id::new("assist-rotation"), menu.response.rect));
    let _ = menu;
}

impl Values<'_> {
    fn draw(&self, ui: &mut egui::Ui) -> Option<Action> {
        let p = *theme::palette(ui.visuals());
        let mut action = None;
        let wide = ui.available_width() >= 610.;
        egui::Frame::none()
            .fill(p.base)
            .rounding(10.)
            .inner_margin(egui::Margin::symmetric(14., 10.))
            .show(ui, |ui| {
                let width = ui.available_width();
                ui.set_width(width);
                let fields = if wide { width - 152. } else { width };
                let font_size = if fields < 430. {
                    19.
                } else if fields < 500. {
                    21.
                } else {
                    24.
                };
                let left = (fields * 0.46).floor();
                if fields >= 380. {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.;
                        ui.vertical(|ui| {
                            ui.set_width(left);
                            self.id_column(ui, font_size, &mut action);
                        });
                        let x = ui.cursor().min.x;
                        ui.add_space(16.);
                        let second = ui.vertical(|ui| {
                            ui.set_width(fields - left - 16.);
                            self.password_column(ui, font_size, &mut action);
                        });
                        ui.painter().vline(
                            x,
                            second.response.rect.y_range(),
                            egui::Stroke::new(1., p.border),
                        );
                        if wide {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| self.copy_both(ui, &mut action),
                            );
                        }
                    });
                } else {
                    self.id_column(ui, font_size, &mut action);
                    ui.separator();
                    self.password_column(ui, font_size, &mut action);
                }
                if !wide {
                    ui.add_space(6.);
                    theme::dialog_actions(ui, |ui| self.copy_both(ui, &mut action));
                }
            });
        action
    }

    fn id_column(&self, ui: &mut egui::Ui, size: f32, action: &mut Option<Action>) {
        ui.horizontal(|ui| {
            ui.spacing_mut().interact_size.y = 19.;
            ui.weak(text("远程协助 ID"));
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.;
            ui.label(egui::RichText::new(self.id).monospace().strong().size(size));
            if copy_icon(ui, matches!(self.copied, Some(Copy::Id)), text("复制 ID")).clicked() {
                *action = Some(Action::Copy(Copy::Id));
            }
        });
    }

    fn password_column(&self, ui: &mut egui::Ui, size: f32, action: &mut Option<Action>) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().interact_size.y = 19.;
            ui.spacing_mut().item_spacing.x = 10.;
            ui.weak(text("临时密码"));
            if let Some(mode) = self.lifetime {
                ui.weak(uu_i18n::format!("剩余 {}", countdown(self.remaining)))
                    .on_hover_text(lifetime_label(mode));
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.;
            if self.busy {
                ui.label(text("协助进行中"));
                return;
            }
            // Never submit the underlying password to a label or tooltip
            // unless the local owner has explicitly opened the eye.
            let value = if self.revealed {
                self.password.unwrap_or(MASK)
            } else {
                MASK
            };
            ui.label(egui::RichText::new(value).monospace().strong().size(size));
            ui.add_enabled_ui(self.password.is_some(), |ui| {
                let tip = text(if self.revealed {
                    "隐藏临时密码"
                } else {
                    "显示临时密码"
                });
                if icon_button(
                    ui,
                    Icon::Eye {
                        hidden: !self.revealed,
                    },
                    tip,
                )
                .clicked()
                {
                    *action = Some(Action::Toggle);
                }
                if copy_icon(
                    ui,
                    matches!(self.copied, Some(Copy::Password)),
                    text("复制密码"),
                )
                .clicked()
                {
                    *action = Some(Action::Copy(Copy::Password));
                }
            });
            if let Some(mode) = self.lifetime {
                rotation_menu(ui, mode, action);
            } else if self.loading {
                ui.spinner();
            }
        });
    }

    fn copy_both(&self, ui: &mut egui::Ui, action: &mut Option<Action>) {
        let label = text(if matches!(self.copied, Some(Copy::Both)) {
            "已复制 ID 和密码"
        } else {
            "复制 ID 和密码"
        });
        if ui
            .add_enabled(self.password.is_some(), theme::primary_button(label))
            .clicked()
        {
            *action = Some(Action::Copy(Copy::Both));
        }
    }
}

/// A local reminder is independent of signed-in remote sessions and of the
/// later, verified one-session approval dialog. Only the owner can copy.
#[derive(Default)]
pub(crate) struct Incoming {
    seen: Option<uuid::Uuid>,
    panel: Option<Panel>,
}

impl Incoming {
    #[cfg(test)]
    pub(crate) fn generated(&mut self, notice: &uu_core::device_auth::AssistanceNotice) {
        self.seen = Some(notice.id);
        self.panel = Some(Panel::generated(&notice.address));
    }

    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        config: Option<&Config>,
        notice: Option<uu_core::device_auth::AssistanceNotice>,
    ) -> bool {
        let Some(notice) = notice.filter(|n| {
            account_client::device_id(&n.address).is_some()
                && assistance_code::target(&n.requester).is_some()
        }) else {
            self.panel = None;
            return false;
        };
        let announce = self.seen != Some(notice.id);
        if announce {
            self.seen = Some(notice.id);
            self.panel = Some(Panel::default());
        }
        let Some(panel) = self.panel.as_mut() else {
            return false;
        };
        let mut open = true;
        let mut dismiss = false;
        theme::dialog(
            ctx,
            "incoming-assistance",
            &mut open,
            text("收到远程协助请求"),
            egui::vec2(502., 352.),
        )
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .resizable(false)
        .default_height(0.)
        .show(ctx, |ui| {
            theme::dialog_body(ui, |ui| {
                ui.strong(uu_i18n::format!(
                    "对方的协助 ID 为 {}",
                    assistance_code::display_id(&notice.requester)
                ));
                ui.weak(super::display_name(&Default::default(), &notice.address));
                ui.add_space(6.);
                ui.label(text("请先与对方核对身份。仅在你要接受帮助时才分享密码。"));
                ui.add_space(8.);
                panel.show(ui, config, &notice.address);
                ui.add_space(8.);
                ui.horizontal_wrapped(|ui| {
                    ui.weak(text("密码不会自动发给对方。"));
                    dismiss = ui
                        .add(theme::secondary_button(text("忽略本次请求")))
                        .clicked();
                });
            });
        });
        if !open || dismiss {
            self.panel = None;
        }
        announce
    }
}

#[cfg(test)]
mod tests;

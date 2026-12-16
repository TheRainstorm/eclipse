//! Show the live local assistance password only while its server panel is open.
use super::{account::runtime, received};
use crate::theme;
use eframe::egui;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use uu_core::internet::{account_client::Assistance as Status, assistance_code};
use uu_core::{
    device_book::Store,
    internet::account_client::{self, AssistanceLifetime},
    Config,
};
use uu_i18n::text;

#[derive(Default)]
pub(super) struct Assistance {
    address: String,
    pending: Option<mpsc::Receiver<Result<Status, String>>>,
    refreshed: Option<Instant>,
    status: Option<Status>,
    lifetime: Option<AssistanceLifetime>,
    error: String,
    copied: Option<Instant>,
    expanded: bool,
    visible: bool,
}
impl Assistance {
    pub(super) fn finish_frame(&mut self) {
        if !std::mem::take(&mut self.visible) && !self.address.is_empty() {
            *self = Self::default();
        }
    }

    /// Use only live account entrances. Local settings can describe disabled
    /// or staged accounts whose protected host has never been online.
    pub(super) fn dashboard(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        endpoints: &[uu_core::host_runtime::EndpointSnapshot],
        names: &super::Names,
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
                let id = assistance_code::short_id(&account_client::device_id(address)?)?;
                Some((
                    address.as_str(),
                    assistance_code::display_id(&id),
                    super::display_name(names, address),
                ))
            })
            .collect();
        let Some((first, ..)) = servers.first() else {
            *self = Self::default();
            return;
        };
        if !servers.iter().any(|(address, ..)| *address == self.address) {
            *self = Self {
                address: (*first).into(),
                ..Self::default()
            };
        }
        let p = *theme::palette(ui.visuals());
        theme::card(ui.visuals()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                theme::section_title(ui, text("远程协助"));
                theme::pill(ui, "TURN", theme::Tone::Success);
                if servers.len() == 1 {
                    ui.weak(&servers[0].2);
                } else {
                    ui.add_space(4.);
                    for (address, _, name) in &servers {
                        if ui
                            .selectable_label(self.address == *address, name)
                            .clicked()
                            && self.address != *address
                        {
                            *self = Self {
                                address: (*address).into(),
                                ..Self::default()
                            };
                        }
                    }
                }
            });
            ui.add_space(8.);
            let (address, id, _) = servers
                .iter()
                .find(|(addr, ..)| *addr == self.address)
                .unwrap();
            self.visible = true;
            let expanded = self.expanded;
            if expanded {
                if ui
                    .add(theme::secondary_button(text("收起本机协助信息")).small())
                    .clicked()
                {
                    *self = Self {
                        address: (*address).to_owned(),
                        ..Self::default()
                    };
                } else {
                    self.panel(ui, config, address);
                }
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.label(text("本机协助 ID"));
                    ui.label(
                        egui::RichText::new(id)
                            .size(22.)
                            .monospace()
                            .strong()
                            .color(p.accent),
                    );
                    if ui.add(theme::secondary_button(text("复制 ID"))).clicked() {
                        ui.ctx().copy_text(id.clone());
                    }
                    if ui
                        .add(theme::primary_button(text("显示临时密码")))
                        .clicked()
                    {
                        self.expanded = true;
                        ui.ctx().request_repaint();
                    }
                });
            }
        });
        ui.add_space(12.);
    }

    pub(super) fn hide_if(&mut self, address: &str) {
        if self.address == address {
            *self = Self::default();
        }
    }

    fn query(&mut self, ctx: &egui::Context, config: &Config, rotate: bool) {
        let config = config.clone();
        let address = self.address.clone();
        let ctx = ctx.clone();
        let (send, result) = mpsc::channel();
        let issue = rotate.then(|| self.lifetime.unwrap_or(AssistanceLifetime::DEFAULT));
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
            let _ = send.send(fetch().map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        if rotate {
            self.status = None;
            self.copied = None;
        }
        self.pending = Some(result);
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, config: Option<&Config>, address: &str) {
        let expanded = self.expanded && self.address == address;
        if ui
            .button(text(if expanded {
                "收起本机协助信息"
            } else {
                "本机远程协助"
            }))
            .clicked()
        {
            *self = Self::default();
            if !expanded {
                self.address = address.into();
                self.expanded = true;
            }
        }
        if !self.expanded || self.address != address {
            return;
        }
        self.visible = true;
        self.panel(ui, config, address);
    }

    fn credential(ui: &mut egui::Ui, label: &str, value: &str, copy: &str) {
        let palette = *theme::palette(ui.visuals());
        ui.horizontal_wrapped(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(86., 32.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(86.);
                    ui.weak(label);
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(156., 32.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(156.);
                    ui.label(
                        egui::RichText::new(value)
                            .monospace()
                            .size(22.)
                            .strong()
                            .color(palette.accent),
                    );
                },
            );
            if ui.add(theme::secondary_button(copy).small()).clicked() {
                ui.ctx().copy_text(value.to_owned());
            }
        });
    }

    pub(super) fn panel(&mut self, ui: &mut egui::Ui, config: Option<&Config>, address: &str) {
        if self.address != address {
            *self = Self {
                address: address.to_owned(),
                ..Self::default()
            };
        }
        if let Some(reply) = received(&self.pending) {
            self.pending = None;
            self.refreshed = Some(Instant::now());
            match reply.and_then(|r| r) {
                Ok(result) => {
                    if self.lifetime.is_none() {
                        self.lifetime = Some(result.lifetime);
                    }
                    self.status = Some(result);
                    self.error.clear();
                }
                Err(error) => {
                    self.status = None;
                    self.error = error;
                }
            }
        }
        let mut rotate = false;
        if let Some(status) = &self.status {
            let id = assistance_code::display_id(&status.device);
            Self::credential(ui, text("本机协助 ID"), &id, text("复制 ID"));
            if status.busy {
                ui.label(text(
                    if matches!(status.lifetime, AssistanceLifetime::Timed { .. }) {
                        "正在远程协助，密码仍按原期限有效。"
                    } else {
                        "正在远程协助，结束后会生成新密码。"
                    },
                ));
            } else {
                let remaining = status.remaining_seconds.map(|seconds| {
                    let elapsed = self.refreshed.map_or(0, |t| t.elapsed().as_secs());
                    u64::from(seconds).saturating_sub(elapsed)
                });
                if let Some(password) = status.password.as_ref().filter(|_| remaining != Some(0)) {
                    Self::credential(ui, text("临时密码"), password.as_str(), text("复制密码"));
                    ui.add_space(6.);
                    ui.horizontal_wrapped(|ui| {
                        let copied = self
                            .copied
                            .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
                        if ui
                            .add(theme::primary_button(text(if copied {
                                "已复制 ID 和密码"
                            } else {
                                "复制 ID 和密码"
                            })))
                            .clicked()
                        {
                            ui.ctx().copy_text(format!("{id} {}", password.as_str()));
                            self.copied = Some(Instant::now());
                            ui.ctx().request_repaint_after(Duration::from_secs(2));
                        }
                        if let Some(seconds) = remaining {
                            let clock = format!("{}:{:02}", seconds / 60, seconds % 60);
                            ui.weak(uu_i18n::format!("剩余 {}", clock));
                        } else {
                            ui.weak(text("一次性"));
                        }
                    });
                } else {
                    ui.weak(text(if remaining == Some(0) {
                        "协助密码已到期，请生成新密码。"
                    } else {
                        "临时密码暂不可用，请确认本机共享在线。"
                    }));
                }
                ui.add_space(6.);
                ui.separator();
                {
                    let selected = self.lifetime.get_or_insert(status.lifetime);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(text("新密码有效期"));
                        theme::Select::from_id_salt("assistance-lifetime")
                            .selected_text(lifetime_label(*selected))
                            .show_ui(ui, |ui| {
                                for seconds in [3600, 1800, 900, 300, 60] {
                                    let mode = AssistanceLifetime::Timed { seconds };
                                    theme::selectable_value(
                                        ui,
                                        selected,
                                        mode,
                                        lifetime_label(mode),
                                    );
                                }
                                theme::selectable_value(
                                    ui,
                                    selected,
                                    AssistanceLifetime::Once,
                                    lifetime_label(AssistanceLifetime::Once),
                                );
                            });
                        rotate = ui
                            .add_enabled(
                                self.pending.is_none(),
                                theme::secondary_button(text("更换临时密码")),
                            )
                            .clicked();
                    });
                }
            }
        }
        if !self.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
        }
        if self.status.is_none() && self.pending.is_some() {
            ui.spinner();
        }
        let delay = Duration::from_secs(3);
        if let Some(config) = config {
            if self.pending.is_none()
                && (rotate || self.refreshed.is_none_or(|t| t.elapsed() >= delay))
            {
                self.query(ui.ctx(), config, rotate);
            }
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    }
}

fn lifetime_label(mode: AssistanceLifetime) -> String {
    match mode {
        AssistanceLifetime::Once => text("一次性").into(),
        AssistanceLifetime::Timed { seconds: 3600 } => text("1 小时").into(),
        AssistanceLifetime::Timed { seconds } => uu_i18n::format!("{} 分钟", seconds / 60),
    }
}

/// A local reminder is independent of signed-in remote sessions and of the
/// later, verified one-session approval dialog. Only the owner can copy.
#[derive(Default)]
pub(crate) struct Incoming {
    seen: Option<uuid::Uuid>,
    panel: Option<Assistance>,
}

impl Incoming {
    #[cfg(test)]
    pub(crate) fn generated(&mut self, notice: &uu_core::device_auth::AssistanceNotice) {
        let device = account_client::device_id(&notice.address).unwrap();
        self.seen = Some(notice.id);
        self.panel = Some(Assistance {
            address: notice.address.clone(),
            lifetime: Some(AssistanceLifetime::DEFAULT),
            status: Some(Status {
                device: assistance_code::short_id(&device).unwrap(),
                password: Some(zeroize::Zeroizing::new("TEST5928".into())),
                busy: false,
                lifetime: AssistanceLifetime::DEFAULT,
                remaining_seconds: Some(890),
            }),
            ..Default::default()
        });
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
            self.panel = Some(Assistance::default());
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
            egui::vec2(432., 388.),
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
                theme::card(ui.visuals()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    panel.panel(ui, config, &notice.address);
                });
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

#[test]
fn assistance_reminders_are_announced_once_and_release_the_password_panel() {
    let ctx = egui::Context::default();
    let mut incoming = Incoming::default();
    let mut notice = uu_core::device_auth::AssistanceNotice {
        id: uuid::Uuid::new_v4(),
        address: format!(
            "wss://signal.example.invalid/v1/signal?account={}",
            "a".repeat(64)
        ),
        requester: "001234567".into(),
    };
    let frame = |incoming: &mut Incoming,
                 notice: Option<uu_core::device_auth::AssistanceNotice>| {
        let mut announce = false;
        let _ = ctx.run(Default::default(), |ctx| {
            announce |= incoming.show(ctx, None, notice.clone());
        });
        announce
    };
    assert!(frame(&mut incoming, Some(notice.clone())));
    assert!(incoming.panel.is_some());
    assert!(!frame(&mut incoming, Some(notice.clone())));
    incoming.panel = None;
    assert!(!frame(&mut incoming, Some(notice.clone())));
    assert!(incoming.panel.is_none());
    notice.id = uuid::Uuid::new_v4();
    assert!(frame(&mut incoming, Some(notice)));
    assert!(!frame(&mut incoming, None));
    assert!(incoming.panel.is_none());
}

#[test]
fn assistance_dashboard_follows_live_turn_ownership_and_forgets_hidden_passwords() {
    use uu_core::{
        device_internet::EndpointStatus,
        host_runtime::{EndpointIdentity, EndpointSnapshot},
    };
    let ctx = egui::Context::default();
    let mut panel = Assistance::default();
    let mut endpoint = EndpointSnapshot {
        identity: EndpointIdentity::Ip,
        name: "Test".into(),
        status: EndpointStatus::Ready,
    };
    let draw = |panel: &mut Assistance, endpoint: &EndpointSnapshot| {
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                panel.dashboard(
                    ui,
                    None,
                    std::slice::from_ref(endpoint),
                    &Default::default(),
                );
            });
        });
        panel.finish_frame();
    };
    draw(&mut panel, &endpoint);
    assert!(panel.address.is_empty());
    let address = format!(
        "wss://signal.example.invalid/v1/signal?account={}",
        "e".repeat(64)
    );
    endpoint.identity = EndpointIdentity::Server {
        id: "fixture".into(),
        address: address.clone(),
    };
    endpoint.status = EndpointStatus::Stopped;
    draw(&mut panel, &endpoint);
    assert!(panel.address.is_empty());
    endpoint.status = EndpointStatus::Ready;
    draw(&mut panel, &endpoint);
    assert_eq!(panel.address, address);
    assert!(panel.status.is_none() && panel.pending.is_none() && !panel.expanded);
    panel.expanded = true;
    panel.status = Some(Status {
        device: "001002003".into(),
        password: Some(zeroize::Zeroizing::new("ABCD6789".into())),
        lifetime: AssistanceLifetime::DEFAULT,
        busy: false,
        remaining_seconds: Some(120),
    });
    draw(&mut panel, &endpoint);
    assert!(panel.status.is_some());
    panel.finish_frame();
    assert!(panel.address.is_empty() && panel.status.is_none());
    draw(&mut panel, &endpoint);
    endpoint.status = EndpointStatus::Error("offline".into());
    draw(&mut panel, &endpoint);
    assert!(panel.address.is_empty());
}

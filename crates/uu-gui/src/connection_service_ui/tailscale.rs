//! A device in a Tailscale directory is a route, not a desktop grant.
use crate::theme;
use eframe::egui;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};
use uu_core::{
    device_book::Destination,
    tailscale::{Mode, Operation, Peer, Snapshot},
    Config,
};
use uu_i18n::text;

#[derive(Clone, Default)]
pub(crate) struct Selection {
    pub mode: Mode,
    peer: Option<(String, IpAddr)>,
}

impl Selection {
    pub fn saved(mode: Mode, id: &str, ip: IpAddr) -> Self {
        Self {
            mode,
            peer: Some((id.to_owned(), ip)),
        }
    }
    pub fn destination(&self, port: u16) -> Option<Destination> {
        let (node, ip) = self.peer.as_ref()?;
        Some(Destination::Tailscale {
            mode: self.mode,
            node: node.clone(),
            address: SocketAddr::new(*ip, port),
        })
    }
    fn select(&mut self, node: &Peer) {
        let address = node
            .ips
            .iter()
            .find(|ip| ip.is_ipv4())
            .or_else(|| node.ips.first());
        self.peer = address.map(|ip| (node.id.clone(), *ip));
    }
}

pub(crate) fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::System => text("使用系统账号"),
        Mode::Embedded => text("Eclipse 内置登录"),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Source {
    mode: Mode,
    state: PathBuf,
    service: bool,
}

impl Source {
    async fn query(&self, op: Operation) -> anyhow::Result<Snapshot> {
        #[cfg(windows)]
        if self.service && self.mode == Mode::Embedded {
            use uu_core::service_admin::{windows::request_owner, Request, Response};
            return match request_owner(Request::Tailscale { operation: op }).await? {
                Response::Tailscale { snapshot } => Ok(snapshot),
                Response::Error { message } => anyhow::bail!(message),
                _ => anyhow::bail!("{}", text("请先更新并启动 Windows 后台服务")),
            };
        }
        uu_core::tailscale::query(&self.state, self.mode, op).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PollKind {
    Starting,
    Login,
}

#[derive(Default)]
pub(crate) struct Panel {
    source: Option<Source>,
    queried: bool,
    pending: Option<(Operation, Receiver<anyhow::Result<Snapshot>>)>,
    view: Option<Snapshot>,
    error: String,
    poll: Option<(PollKind, Instant, Instant)>,
    confirm_logout: bool,
    filter: String,
}

impl Panel {
    fn start(&mut self, ctx: &egui::Context, op: Operation) {
        let Some(source) = self.source.clone() else {
            return;
        };
        if self.pending.is_some() {
            return;
        }
        self.error.clear();
        self.pending = Some((
            op,
            crate::report_view::background(ctx, move || {
                super::runtime()?.block_on(source.query(op))
            }),
        ));
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some((op, rx)) = &self.pending {
            let op = *op;
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(200));
                    return;
                }
                Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("Tailscale 组件已退出")),
            };
            self.pending = None;
            match result {
                Ok(snapshot) => {
                    if op == Operation::Login {
                        if let Some(url) = snapshot.login_url() {
                            ctx.open_url(egui::OpenUrl::new_tab(url));
                        }
                    }
                    if snapshot.running() || op == Operation::Logout {
                        self.poll = None;
                    } else if op == Operation::Login {
                        let now = Instant::now();
                        self.poll = Some((
                            PollKind::Login,
                            now + Duration::from_secs(2),
                            now + Duration::from_secs(180),
                        ));
                    } else if snapshot.starting() {
                        if !matches!(self.poll, Some((PollKind::Login, _, _))) {
                            let now = Instant::now();
                            let until = self
                                .poll
                                .map(|(_, _, until)| until)
                                .unwrap_or_else(|| now + Duration::from_secs(15));
                            self.poll =
                                Some((PollKind::Starting, now + Duration::from_secs(1), until));
                        }
                    } else if matches!(self.poll, Some((PollKind::Starting, _, _))) {
                        self.poll = None;
                    }
                    self.view = Some(snapshot);
                }
                Err(error) => {
                    self.error = text(&format!("{error:#}")).to_owned();
                    self.view = None;
                    self.poll = None;
                }
            }
        }
        if let Some((kind, next, until)) = self.poll {
            let now = Instant::now();
            if now >= until {
                self.poll = None;
            } else if now >= next {
                let interval = match kind {
                    PollKind::Starting => Duration::from_secs(1),
                    PollKind::Login => Duration::from_secs(2),
                };
                self.poll = Some((kind, now + interval, until));
                self.start(ctx, Operation::Status);
            } else {
                ctx.request_repaint_after(next - now)
            }
        }
    }

    fn account(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        mode: Mode,
        service: bool,
    ) {
        let source = config.map(|config| Source {
            mode,
            state: config.state_dir.clone(),
            service,
        });
        if self.source != source {
            *self = Self {
                source,
                ..Self::default()
            };
        }
        // Operation::Status never starts an uninitialized embedded node or
        // opens a browser login page, so refreshing once per source is safe.
        if !self.queried
            && self.source.is_some()
            && self.pending.is_none()
            && self.view.is_none()
            && (!service || ui.is_enabled())
        {
            self.queried = true;
            self.start(ui.ctx(), Operation::Status);
        }
        if self.source.is_none() && self.view.is_none() {
            ui.weak(text("当前配置不可用"));
            return;
        }
        self.poll(ui.ctx());
        let busy = self.pending.is_some();
        let running = self.view.as_ref().is_some_and(Snapshot::running);
        let waiting_login = matches!(self.poll, Some((PollKind::Login, _, _)));
        let checking_status = (self.view.is_none() && busy)
            || (self.view.as_ref().is_some_and(Snapshot::starting)
                && matches!(self.poll, Some((PollKind::Starting, _, _))));
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            if let Some(view) = &self.view {
                if running {
                    theme::pill(ui, text("节点已登录"), theme::Tone::Success);
                    ui.label(egui::RichText::new(&view.node.name).strong());
                    if let Some(ip) = view.node.ips.first() {
                        ui.add(egui::Label::new(ip.to_string()).selectable(true));
                    }
                } else {
                    let label = match view.state.as_str() {
                        "NeedsMachineAuth" => text("请在 Tailscale 管理台批准此设备"),
                        _ if view.starting() => text("正在连接…"),
                        _ if waiting_login => text("等待浏览器授权…"),
                        _ => text("尚未登录"),
                    };
                    ui.weak(label);
                }
            } else if checking_status {
                ui.weak(text("正在连接…"));
            }
            if !running && !checking_status {
                let label = if waiting_login {
                    text("重新打开登录页")
                } else if mode == Mode::System && self.view.is_none() {
                    text("读取系统设备")
                } else {
                    text("登录 Tailscale")
                };
                if ui
                    .add_enabled(!busy, theme::primary_button(label).small())
                    .clicked()
                {
                    action = Some(if mode == Mode::System && self.view.is_none() {
                        Operation::Status
                    } else {
                        Operation::Login
                    });
                }
            }
            if (self.view.is_some() || mode == Mode::Embedded)
                && ui
                    .add_enabled(!busy, theme::secondary_button(text("刷新")).small())
                    .clicked()
            {
                action = Some(Operation::Status);
            }
            if running
                && mode == Mode::Embedded
                && ui
                    .add_enabled(!busy, theme::ghost_button(text("退出节点")).small())
                    .clicked()
            {
                self.confirm_logout = true;
            }
            if busy || checking_status {
                ui.spinner();
            }
        });
        if self.confirm_logout {
            ui.label(text("退出会中断使用这个内置节点的连接。"));
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!busy, theme::secondary_button(text("确认退出")).small())
                    .clicked()
                {
                    self.confirm_logout = false;
                    action = Some(Operation::Logout);
                    self.view = None;
                }
                if ui.add(theme::ghost_button(text("取消")).small()).clicked() {
                    self.confirm_logout = false;
                }
            });
        }
        if !self.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
        }
        if let Some(op) = action {
            self.start(ui.ctx(), op);
        }
    }

    /// Returns `true` when the user clicks the one-click action to enable
    /// embedded Tailscale sharing and apply/restart the host service.
    pub fn host(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        service: bool,
        enabled: &mut bool,
    ) -> bool {
        let mut quick_apply = false;
        ui.horizontal_wrapped(|ui| {
            theme::section_title(ui, "Tailscale");
            theme::compact_switch(ui, enabled, text("内置节点共享"));
        });
        ui.weak(text("已安装系统 Tailscale 时可直接使用 IP 直连。内置节点使用相同服务端口，无需安装系统客户端。"));
        if service {
            ui.weak(text("后台服务运行时，连接服务与添加设备共用同一个内置节点。"));
        }
        ui.add_space(4.);
        let was_waiting_login = matches!(self.poll, Some((PollKind::Login, _, _)));
        self.account(ui, config, Mode::Embedded, service);
        if !was_waiting_login && matches!(self.poll, Some((PollKind::Login, _, _))) {
            *enabled = true;
        }
        if self.sharing_disabled_hint(*enabled) {
            ui.add_space(4.);
            ui.colored_label(
                theme::palette(ui.visuals()).warning,
                text(if service {
                    "内置节点已登录，但“内置节点共享”尚未开启；未开启时节点会在空闲 30 秒后离线，且其他设备无法通过 Tailscale 连接本机。"
                } else {
                    "内置节点已登录，但“内置节点共享”尚未开启；未开启时其他设备无法通过 Tailscale 连接本机。"
                }),
            );
            ui.add_space(4.);
            let button_label = if service {
                text("立即开启共享并重启服务")
            } else {
                text("立即开启内置节点共享")
            };
            if ui.add(theme::primary_button(button_label).small()).clicked() {
                *enabled = true;
                quick_apply = true;
            }
        }
        quick_apply
    }

    fn sharing_disabled_hint(&self, enabled: bool) -> bool {
        !enabled && self.view.as_ref().is_some_and(Snapshot::running)
    }

    pub fn picker(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        choice: &mut Selection,
        port: &mut u16,
    ) {
        let before = choice.mode;
        ui.horizontal_wrapped(|ui| {
            for mode in [Mode::Embedded, Mode::System] {
                theme::tab_value(ui, &mut choice.mode, mode, mode_name(mode));
            }
        });
        if before != choice.mode {
            choice.peer = None;
        }
        ui.add_space(6.);
        self.account(ui, config, choice.mode, false);
        if self
            .pending
            .as_ref()
            .is_some_and(|(op, _)| *op == Operation::Logout)
        {
            choice.peer = None;
        }
        if let Some(view) = self.view.as_ref().filter(|v| v.running()) {
            if let Some((id, _)) = &choice.peer {
                let current = view.peers.iter().find(|p| &p.id == id);
                if let Some(node) = current {
                    choice.select(node);
                } else {
                    choice.peer = None;
                }
            }
            if view.peers.is_empty() {
                ui.weak(text("当前网络没有其他设备。"));
            } else {
                ui.add_space(5.);
                if view.peers.len() > 5 {
                    theme::text_input(
                        ui,
                        &mut self.filter,
                        text("按名称或 Tailscale 地址筛选"),
                        f32::INFINITY,
                    );
                } else {
                    self.filter.clear();
                }
                let query = self.filter.trim().to_lowercase();
                egui::ScrollArea::vertical()
                    .id_salt("tailnet-peers")
                    .max_height(152.)
                    .show(ui, |ui| {
                        for node in &view.peers {
                            if !query.is_empty()
                                && !node.name.to_lowercase().contains(&query)
                                && !node.dns.to_lowercase().contains(&query)
                                && !node.ips.iter().any(|ip| ip.to_string().contains(&query))
                            {
                                continue;
                            }
                            let Some(ip) = node
                                .ips
                                .iter()
                                .find(|ip| ip.is_ipv4())
                                .or_else(|| node.ips.first())
                            else {
                                continue;
                            };
                            let selected =
                                choice.peer.as_ref().is_some_and(|(id, _)| id == &node.id);
                            let name = if node.name.is_empty() {
                                &node.dns
                            } else {
                                &node.name
                            };
                            let online = if node.online {
                                text("在线")
                            } else {
                                text("离线")
                            };
                            let label = format!("{name}  ·  {ip}  ·  {online}");
                            if theme::selectable_label(ui, selected, &label)
                                .on_hover_text(&node.dns)
                                .clicked()
                            {
                                choice.select(node);
                            }
                        }
                    });
            }
        } else if let Some((_, ip)) = &choice.peer {
            ui.label(ip.to_string());
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(text("服务端口 · TCP"));
            theme::number_input(ui, egui::DragValue::new(port).range(1..=65535));
        });
        ui.weak(text(
            "请选择已开启 Eclipse 共享的设备。在线状态来自 Tailscale，首次串流仍需配对。",
        ));
    }

    pub fn name(&self, selection: &Selection) -> Option<&str> {
        let (id, _) = selection.peer.as_ref()?;
        self.view
            .as_ref()?
            .peers
            .iter()
            .find(|node| node.id == *id)
            .map(|node| node.name.as_str())
    }
}

#[cfg(test)]
impl Panel {
    pub(crate) fn seed(&mut self, selection: &mut Selection) {
        let view: Snapshot=serde_json::from_value(serde_json::json!({
            "state":"Running",
            "self":{"id":"fixture","name":"Eclipse Laptop","dns":"laptop.example.test","ips":["100.109.4.2"],"online":true},
            "peers":[
                {"id":"fixture-a","name":"Studio","dns":"studio.example.test","ips":["100.109.4.10"],"online":true},
                {"id":"fixture-b","name":"Living room","dns":"home.example.test","ips":["100.109.4.11"],"online":true},
                {"id":"fixture-c","name":"Traveler","dns":"travel.example.test","ips":["100.109.4.12"],"online":false}
            ]
        })).unwrap();
        selection.mode = Mode::Embedded;
        selection.select(&view.peers[0]);
        self.view = Some(view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn snapshot(state: &str, ips: &[&str]) -> Snapshot {
        serde_json::from_value(serde_json::json!({
            "state": state,
            "self": {"id": "self-1", "name": "Node", "dns": "node.example.test", "ips": ips, "online": state == "Running"},
            "peers": []
        }))
        .unwrap()
    }

    fn deliver(panel: &mut Panel, ctx: &egui::Context, op: Operation, view: Snapshot) {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(view)).unwrap();
        panel.pending = Some((op, rx));
        panel.poll(ctx);
    }

    #[test]
    fn starting_status_polls_until_running_and_stops_when_settled() {
        let ctx = egui::Context::default();
        let mut panel = Panel::default();

        deliver(&mut panel, &ctx, Operation::Status, snapshot("NoState", &[]));
        assert!(matches!(panel.poll, Some((PollKind::Starting, _, _))));

        deliver(&mut panel, &ctx, Operation::Status, snapshot("Starting", &[]));
        assert!(matches!(panel.poll, Some((PollKind::Starting, _, _))));

        deliver(
            &mut panel,
            &ctx,
            Operation::Status,
            snapshot("Running", &["100.109.4.2"]),
        );
        assert!(panel.poll.is_none());
        assert!(panel.view.as_ref().is_some_and(Snapshot::running));

        deliver(&mut panel, &ctx, Operation::Status, snapshot("Starting", &[]));
        assert!(matches!(panel.poll, Some((PollKind::Starting, _, _))));
        deliver(
            &mut panel,
            &ctx,
            Operation::Status,
            snapshot("NeedsLogin", &[]),
        );
        assert!(panel.poll.is_none());
    }

    #[test]
    fn login_poll_is_not_downgraded_by_starting_status() {
        let ctx = egui::Context::default();
        let mut panel = Panel::default();

        deliver(
            &mut panel,
            &ctx,
            Operation::Login,
            snapshot("NeedsLogin", &[]),
        );
        assert!(matches!(panel.poll, Some((PollKind::Login, _, _))));

        deliver(&mut panel, &ctx, Operation::Status, snapshot("Starting", &[]));
        assert!(matches!(panel.poll, Some((PollKind::Login, _, _))));

        deliver(
            &mut panel,
            &ctx,
            Operation::Status,
            snapshot("Running", &["100.109.4.2"]),
        );
        assert!(panel.poll.is_none());
    }

    #[test]
    fn default_tailscale_mode_is_embedded() {
        assert_eq!(Mode::default(), Mode::Embedded);
        assert_eq!(Selection::default().mode, Mode::Embedded);
    }

    #[test]
    fn signed_in_host_warns_when_embedded_sharing_is_disabled() {
        let ctx = egui::Context::default();
        let mut panel = Panel::default();
        assert!(!panel.sharing_disabled_hint(false));

        deliver(
            &mut panel,
            &ctx,
            Operation::Status,
            snapshot("NeedsLogin", &[]),
        );
        assert!(!panel.sharing_disabled_hint(false));

        deliver(
            &mut panel,
            &ctx,
            Operation::Status,
            snapshot("Running", &["100.109.4.2"]),
        );
        assert!(panel.sharing_disabled_hint(false));
        assert!(!panel.sharing_disabled_hint(true));
    }
}

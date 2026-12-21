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

#[derive(Default)]
pub(crate) struct Panel {
    source: Option<Source>,
    pending: Option<(Operation, Receiver<anyhow::Result<Snapshot>>)>,
    view: Option<Snapshot>,
    error: String,
    poll: Option<(Instant, Instant)>,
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
                        self.poll =
                            Some((now + Duration::from_secs(2), now + Duration::from_secs(180)));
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
        if let Some((next, until)) = self.poll {
            let now = Instant::now();
            if now >= until {
                self.poll = None;
            } else if now >= next {
                self.poll = Some((now + Duration::from_secs(2), until));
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
        active: bool,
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
            // An explicitly selected system directory or previously activated
            // node can refresh itself. Never start a fresh node just by opening
            // the host settings or initiate browser login without a click.
            if active
                || mode == Mode::System
                || (!service
                    && config.is_some_and(|cfg| cfg.state_dir.join("tailscale/hostname").is_file()))
            {
                self.start(ui.ctx(), Operation::Status);
            }
        }
        if self.source.is_none() && self.view.is_none() {
            ui.weak(text("当前配置不可用"));
            return;
        }
        self.poll(ui.ctx());
        let busy = self.pending.is_some();
        let running = self.view.as_ref().is_some_and(Snapshot::running);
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
                        "Starting" => text("正在连接…"),
                        _ if self.poll.is_some() => text("等待浏览器授权…"),
                        _ => text("尚未登录"),
                    };
                    ui.weak(label);
                }
            }
            if !running {
                let label = if self.poll.is_some() {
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
            if busy {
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

    pub fn host(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        service: bool,
        enabled: &mut bool,
    ) {
        ui.horizontal_wrapped(|ui| {
            theme::section_title(ui, "Tailscale");
            theme::compact_switch(ui, enabled, text("内置节点共享"));
        });
        ui.weak(text("已安装系统 Tailscale 时可直接使用 IP 直连。内置节点使用相同服务端口，无需安装系统客户端。"));
        if service {
            ui.weak(text("后台服务单独登录，客户端账号不会自动共享。"));
        }
        ui.add_space(4.);
        self.account(ui, config, Mode::Embedded, service, *enabled);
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
            for mode in [Mode::System, Mode::Embedded] {
                theme::tab_value(ui, &mut choice.mode, mode, mode_name(mode));
            }
        });
        if before != choice.mode {
            choice.peer = None;
        }
        ui.add_space(6.);
        self.account(ui, config, choice.mode, false, choice.peer.is_some());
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

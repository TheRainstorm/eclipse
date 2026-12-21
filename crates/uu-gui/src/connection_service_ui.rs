//! Shared enrollment and online-device controls for foreground and installed hosts.
use eframe::egui;
mod account;
mod remembered_login;
mod account_network;
pub(crate) mod assistance;
pub(crate) use account::runtime;
mod browser_link;
mod directory;
mod enrollment;
mod servers;
mod labels;
pub(crate) mod removal;
pub(crate) mod device_picker;
pub(crate) mod endpoint;
pub(crate) mod status;
pub(crate) mod community;
pub(crate) mod tailscale;

/// The service landing page owns live status. Rarely changed media settings
/// share one secondary group without changing their per-section draft scopes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Section {
    #[default]
    Management = 0,
    Input = 1,
    AudioVideo = 2,
    Encoder = 3,
    Pairing = 4,
    Connections = 5,
    #[cfg(windows)]
    VirtualDisplays = 6,
}

impl Section {
    pub(crate) fn scope(self) -> crate::ui_feedback::Scope {
        crate::ui_feedback::Scope::Services(self as u8)
    }

    pub(crate) fn navigation(&mut self, ui: &mut egui::Ui) {
        use crate::theme;
        use uu_i18n::text;
        use uu_plugin_sdk::ui::Icon;
        let media = |s| matches!(s, Self::AudioVideo | Self::Input | Self::Encoder);
        let active = if media(*self) { *self } else { Self::AudioVideo };
        theme::section_tabs(ui, self, &[
            (Self::Management, Icon::Grid, text("服务管理")),
            (Self::Connections, Icon::Globe, text("连接服务")),
            #[cfg(windows)]
            (Self::VirtualDisplays, Icon::Desktop, text("虚拟显示器")),
            (Self::Pairing, Icon::Link, text("配对设置")),
            (active, Icon::Encoding, text("串流参数")),
        ]);
        if media(*self) {
            ui.add_space(8.);
            ui.horizontal_wrapped(|ui| {
                for (tab, label) in [
                    (Self::AudioVideo, text("音频 / 视频")),
                    (Self::Input, text("输入")),
                    (Self::Encoder, text("编码器")),
                ] {
                    theme::tab_value(ui, self, tab, label);
                }
            });
        }
    }
}

/// The installed and foreground hosts edit the same listener settings.
/// The caller owns the draft, save boundary, and enabled state.
pub(crate) fn ip_settings(
    ui: &mut egui::Ui,
    enabled: &mut bool,
    ipv6: &mut bool,
    service_port: &mut u16,
    discovery_port: &mut u16,
    stream_ports: &mut uu_core::stream_ports::UdpPorts,
) {
    use crate::theme;
    fn port(ui: &mut egui::Ui, title: &str, value: &mut u16) {
        let p = theme::palette(ui.visuals());
        egui::Frame::none().fill(p.base).rounding(8.)
            .inner_margin(egui::Margin::symmetric(10., 5.))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(title);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        theme::number_input(ui, egui::DragValue::new(value).range(1..=65535));
                    });
                });
            });
    }
    ui.horizontal_wrapped(|ui| {
        theme::section_title(ui, uu_i18n::text("IP 直连"))
            .on_hover_text(uu_i18n::text("同一网络或已有路由时直接连接，默认开启。"));
        theme::compact_switch(ui, enabled, uu_i18n::text("允许 IP 连接"));
        ui.add_enabled_ui(*enabled, |ui| {
            theme::compact_switch(ui, ipv6, uu_i18n::text("启用 IPv6")).on_hover_text(
                uu_i18n::text("允许通过 IPv6 地址直连，默认开启。关闭后仅监听 IPv4；保存并重启服务后生效。"),
            );
        });
    });
    let tcp = uu_i18n::text("服务端口 · TCP");
    let udp = uu_i18n::text("发现端口 · UDP");
    if ui.available_width() >= 440. {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.x = 12.;
            ui.columns(2, |cols| {
                port(&mut cols[0], tcp, service_port);
                port(&mut cols[1], udp, discovery_port);
            });
        });
    } else {
        port(ui, tcp, service_port);
        port(ui, udp, discovery_port);
    }
    streaming_udp_ports(ui, stream_ports);
}

fn streaming_udp_ports(ui: &mut egui::Ui, ports: &mut uu_core::stream_ports::UdpPorts) {
    use uu_core::stream_ports::UdpRange;

    fn range(ui: &mut egui::Ui, label: &str, ports: &mut UdpRange) {
        ui.horizontal_wrapped(|ui| {
            ui.label(label);
            crate::theme::number_input(ui, egui::DragValue::new(&mut ports.first).range(1..=65535));
            ui.label("–");
            crate::theme::number_input(ui, egui::DragValue::new(&mut ports.last).range(1..=65535));
        });
    }

    ui.collapsing(uu_i18n::text("串流 UDP 端口"), |ui| {
        range(ui, uu_i18n::text("IP 直连范围"), &mut ports.ip);
        let mut separate = ports.account.is_some();
        if crate::theme::switch(ui, &mut separate, uu_i18n::text("为 TURN 账号连接单独分配 UDP 端口")).changed() {
            ports.account = separate.then_some(UdpRange::ACCOUNT_TRIAL);
        }
        if let Some(account) = &mut ports.account {
            range(ui, uu_i18n::text("TURN 账号范围"), account);
        }
        ui.weak(uu_i18n::text("IP 直连范围如有变动，请同步检查主机防火墙和既有路由器转发。账号范围在本机按需使用。"));
    });
}

#[cfg(any(windows, test))]
mod pending;
pub(crate) use directory::Directory;
pub(crate) use enrollment::Join;
pub(crate) use servers::{Server, ServerAction, Servers};
pub(crate) use labels::{address_key, display_name, route_name, Labels, Names};
use std::sync::mpsc;

pub(crate) fn received<T>(job: &Option<mpsc::Receiver<T>>) -> Option<Result<T, String>> {
    match job.as_ref()?.try_recv() {
        Ok(value) => Some(Ok(value)),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(uu_i18n::text(
            "后台操作未返回结果，请刷新确认状态。",
        )
        .into())),
    }
}

const SKIP_CERTIFICATE: &str = "临时跳过服务器证书校验";
const RUNTIME_CERTIFICATE: &str = "校验服务器证书";
const CERTIFICATE_RISK: &str = "冒充此服务器的人可能获取你的账号密码和设备凭据。";

fn certificate_choice(ui: &mut eframe::egui::Ui, skip: &mut bool) {
    crate::theme::compact_switch(ui, skip, uu_i18n::text(SKIP_CERTIFICATE))
        .on_hover_text(uu_i18n::text("仅用于当前账号登录窗口的后续请求，不保存证书校验选择。"));
    if *skip {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger, uu_i18n::text(CERTIFICATE_RISK));
    }
}

fn runtime_certificate_choice(ui: &mut eframe::egui::Ui, skip: &mut bool, enabled: bool) -> bool {
    let mut verify = !*skip;
    let changed = ui.add_enabled_ui(enabled, |ui|
        crate::theme::setting_switch(ui, &mut verify, uu_i18n::text(RUNTIME_CERTIFICATE)))
        .inner.on_hover_text(uu_i18n::text("仅影响后续实际设备连接；本机共享入口将在已有会话结束后按新策略重新上线。"))
        .changed();
    *skip = !verify;
    if *skip {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger,
            uu_i18n::text("本次运行不校验此服务器证书，重启后恢复校验。"));
    } else if enabled {
        ui.weak(uu_i18n::text("仅对本次运行生效，重启后默认校验。"));
    }
    changed
}

/// Account password edits must not keep an undo/redo copy in egui's
/// longer-lived widget state after the dialog changes identity or closes.
pub(super) fn clear_password_history(response: &eframe::egui::Response) {
    use eframe::egui::TextEdit;
    if let Some(mut state) = TextEdit::load_state(&response.ctx, response.id) {
        state.clear_undoer();
        TextEdit::store_state(&response.ctx, response.id, state);
    }
}

//! Connection drafts own only listener fields; media drafts cannot replay them.
use super::{card, egui, muted, theme, Action, Info, Sharing, Workspace};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Draft {
    ip_enabled: bool,
    ipv6_enabled: bool,
    service_port: u16,
    discovery_port: u16,
    stream_udp_ports: uu_core::stream_ports::UdpPorts,
    plugin_services: Vec<String>,
    community_mesh_enabled: Option<bool>,
    community_mesh: Vec<uu_core::internet::community::mesh::Point>,
}
impl From<&Sharing> for Draft {
    fn from(s: &Sharing) -> Self {
        Self {
            ip_enabled: s.ip_enabled,
            ipv6_enabled: s.ipv6_enabled,
            service_port: s.service_port,
            discovery_port: s.discovery_port,
            stream_udp_ports: s.stream_udp_ports,
            plugin_services: s.plugin_services.clone(),
            community_mesh: s.community_mesh.clone(),
            community_mesh_enabled: s.community_mesh_enabled,
        }
    }
}
impl Draft {
    fn mesh_enabled(&self) -> bool {
        self.community_mesh_enabled.unwrap_or(!self.community_mesh.is_empty())
    }
    pub(super) fn apply_to(self, settings: &mut Sharing) {
        settings.ip_enabled = self.ip_enabled;
        settings.ipv6_enabled = self.ipv6_enabled;
        settings.service_port = self.service_port;
        settings.discovery_port = self.discovery_port;
        settings.stream_udp_ports = self.stream_udp_ports;
        settings.plugin_services = self.plugin_services;
        settings.community_mesh = self.community_mesh;
        settings.community_mesh_enabled = self.community_mesh_enabled;
    }
}
impl Workspace {
    fn save_connection_settings(&mut self, restart: bool) -> bool {
        let Some(draft) = self.connection_draft.clone() else {
            return true;
        };
        let result = self
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(uu_i18n::text("设备配置不可用")))
            .and_then(|store| {
                if draft.mesh_enabled() && (restart || !self.book.sharing.mesh_enabled()) {
                    let config = self.service_config.as_ref()
                        .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("当前配置不可用")))?;
                    uu_core::internet::community::bootstrap::load(config)?;
                }
                store.edit(|book| {
                    draft.apply_to(&mut book.sharing);
                    Ok(())
                })
            });
        let saved = result.is_ok();
        match result {
            Ok(()) => {
                self.connection_draft = None;
                self.feedback.success(
                    self.service_scope(),
                    uu_i18n::text("服务端设置已保存，下次启动生效"),
                );
            }
            Err(error) => self.feedback.error(
                self.service_scope(),
                uu_i18n::format!("无法保存连接服务：{error:#}"),
            ),
        }
        self.refresh();
        saved
    }
    pub(super) fn services(
        &mut self,
        ui: &mut egui::Ui,
        info: &Info,
        actions: &mut Vec<Action>,
        connection: &mut dyn FnMut(&mut egui::Ui, Option<&str>),
    ) {
        let locked = self.host.stopping();
        let mut draft = self
            .connection_draft
            .clone()
            .unwrap_or_else(|| Draft::from(&self.book.sharing));
        draft.ip_enabled = true;
        if self.host.running() {
            muted(
                ui,
                uu_i18n::text("连接入口修改后保存，下次启动服务生效。可保存并重启服务立即应用。"),
            );
        }
        card(ui, |ui| {
            ui.strong(uu_i18n::text("IP 直连"));
            muted(
                ui,
                uu_i18n::text("同一网络或已有路由时直接连接，默认开启。"),
            );
            ui.add_enabled_ui(!locked, |ui| {
                crate::theme::switch(ui, &mut draft.ipv6_enabled, uu_i18n::text("启用 IPv6"))
                    .on_hover_text(uu_i18n::text(
                    "允许通过 IPv6 地址直连，默认开启。关闭后仅监听 IPv4；保存并重启服务后生效。",
                ));
                egui::Grid::new("connection-ip-ports")
                    .spacing([20., 10.])
                    .show(ui, |ui| {
                        ui.label(uu_i18n::text("服务端口 · TCP"));
                        crate::theme::number_input(
                            ui,
                            egui::DragValue::new(&mut draft.service_port).range(1..=65535),
                        );
                        ui.end_row();
                        ui.label(uu_i18n::text("发现端口 · UDP"));
                        crate::theme::number_input(
                            ui,
                            egui::DragValue::new(&mut draft.discovery_port).range(1..=65535),
                        );
                        ui.end_row();
                    });
                crate::connection_service_ui::streaming_udp_ports(ui, &mut draft.stream_udp_ports);
            });
            self.endpoint_state(ui, &uu_core::host_runtime::EndpointIdentity::Ip);
            ui.collapsing(uu_i18n::text("本机地址"), |ui| {
                if let Ok(addresses) = crate::native_interfaces::enumerate() {
                    for address in addresses
                        .into_iter()
                        .filter(|a| a.ip.is_ipv4() || draft.ipv6_enabled)
                    {
                        let endpoint =
                            std::net::SocketAddr::new(address.ip, draft.service_port).to_string();
                        ui.horizontal(|ui| {
                            ui.monospace(&endpoint);
                            if ui
                                .add(crate::theme::secondary_button(uu_i18n::text("复制")).small())
                                .clicked()
                            {
                                ui.ctx().copy_text(endpoint);
                            }
                        });
                    }
                }
                muted(
                    ui,
                    uu_i18n::text("手动输入可达地址支持跨网段；自动发现通常不跨路由。"),
                );
            });
        });
        #[cfg(not(windows))]
        {
            use crate::connection_service_ui::endpoint;
            use uu_core::host_runtime::EndpointIdentity;
            for snapshot in self.host.endpoint_snapshots().into_iter()
                .filter(|entry| matches!(&entry.identity, EndpointIdentity::Server { .. })) {
                if endpoint::account_row(ui, &snapshot, self.servers.labels().names(), !locked) {
                    let scope = self.service_scope();
                    match self.host.reconnect_account(&snapshot.identity) {
                        Ok(()) => self.feedback.success(scope, endpoint::reconnect_queued()),
                        Err(error) => self.feedback.error(scope, error.to_string()),
                    }
                }
            }
            let servers: Vec<_> = self
                .book
                .services
                .iter()
                .map(crate::connection_service_ui::Server::from)
                .collect();
            if let Some(action) =
                self.servers
                    .show(ui, self.service_config.as_ref(), &servers, !locked)
            {
                let temporary = matches!(&action, crate::connection_service_ui::ServerAction::SetVerification { .. });
                let result = self
                    .store
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!(uu_i18n::text("设备配置不可用")))
                    .and_then(|store| match action {
                        crate::connection_service_ui::ServerAction::Remove { id } => {
                            store.remove_service(&id)
                        }
                        crate::connection_service_ui::ServerAction::SetVerification { id, insecure_skip_verify } =>
                            store.set_temporary_verification(&id, insecure_skip_verify).map(|_| ()),
                        crate::connection_service_ui::ServerAction::SetEnabled { id, enabled } => {
                            store.edit(|book| {
                                let service = book
                                    .services
                                    .iter_mut()
                                    .find(|service| service.id == id)
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(uu_i18n::text("服务器已移除"))
                                    })?;
                                service.host_enabled = enabled;
                                Ok(())
                            })
                        }
                    });
                match result {
                    Ok(()) => self.feedback.success(
                        self.service_scope(),
                        uu_i18n::text(if temporary {
                            "本次运行的证书校验选择已更新。"
                        } else {
                            "服务器配置已保存；重启服务后使用新入口。"
                        }),
                    ),
                    Err(error) => self.feedback.error(self.service_scope(), error.to_string()),
                }
                if temporary {
                    self.servers.verification_changed();
                    self.presence.refresh();
                }
                self.refresh();
            }
        }
        card(ui, |ui| {
            use crate::connection_service_ui::community;
            use uu_core::host_runtime::EndpointIdentity;
            ui.strong(uu_i18n::text("社区网络"));
            muted(ui, uu_i18n::text("社区节点只帮助设备直连。入口离线时会寻找已知的其他节点，不中转串流。"));
            community::mesh_settings(ui,self.service_config.as_ref(),&mut draft.community_mesh,&mut draft.community_mesh_enabled,!locked);
            let mut action = |ui: &mut egui::Ui, identity: EndpointIdentity, configured: bool| {
                self.endpoint_state(ui, &identity);
                if (self.host.running() || configured) && ui.add_enabled(self.host.community_ready(&identity),
                    crate::theme::secondary_button(uu_i18n::text("复制设备码并允许配对"))).clicked() {
                    let scope = self.service_scope();
                    match self.host.community_contact(&identity, self.service_config.as_ref()) {
                        Ok(code) => {
                            ui.ctx().copy_text(code);
                            self.feedback.success(scope, uu_i18n::text("设备码已复制。请在另一台设备粘贴，配对窗口开放 5 分钟。"));
                        }
                        Err(error) => self.feedback.error(scope, error.to_string()),
                    }
                }
            };
            action(ui,EndpointIdentity::CommunityMesh,draft.mesh_enabled());
        });
        for provider in &info.providers {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(provider.name);
                    let mut enabled = draft.plugin_services.iter().any(|id| id == provider.id);
                    if ui
                        .add_enabled_ui(!locked, |ui| {
                            crate::theme::switch(ui, &mut enabled, uu_i18n::text("启用"))
                        })
                        .inner
                        .changed()
                    {
                        draft.plugin_services.retain(|id| id != provider.id);
                        if enabled {
                            draft.plugin_services.push(provider.id.into());
                        }
                    }
                });
                self.endpoint_state(ui, &uu_core::host_runtime::EndpointIdentity::Plugin {id:provider.id.into()});
                connection(ui, Some(provider.id));
            });
        }
        connection(ui, None);
        self.connection_draft = Some(draft);
        ui.add_space(12.);
        let dirty = self
            .connection_draft
            .as_ref()
            .is_some_and(|d| *d != Draft::from(&self.book.sharing))
            || !self.book.sharing.ip_enabled;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !locked && dirty,
                    theme::primary_button(uu_i18n::text("保存设置")),
                )
                .clicked()
            {
                self.save_connection_settings(false);
            }
            if ui
                .add_enabled(
                    !locked && dirty,
                    theme::secondary_button(uu_i18n::text("还原修改")),
                )
                .clicked()
            {
                self.connection_draft = None;
            }
            if ui
                .add_enabled(
                    !locked,
                    theme::secondary_button(uu_i18n::text("保存并重启服务")),
                )
                .clicked()
                && self.save_connection_settings(true)
            {
                actions.push(if self.host.running() {
                    Action::RestartSharing
                } else {
                    Action::StartSharing
                });
            }
        });
        if dirty {
            muted(ui, uu_i18n::text("有未保存的修改"));
        }
        if self.host.running() {
            muted(
                ui,
                uu_i18n::text("已运行的服务继续使用启动时配置；服务器配置更改在下次启动生效。"),
            );
        }
    }
}

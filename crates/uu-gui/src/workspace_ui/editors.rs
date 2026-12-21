//! Editors keep the draft through validation errors and suspended server setup.
use super::{
    assistance, field, muted, primary, Action, ClientEditorScope, DeviceEditor, Info, LaunchConfig,
    Page, RouteKind, Workspace,
};
use crate::theme;
use eframe::egui;

enum DeviceChoice {
    Servers,
    Save { connect: bool },
    Assistance { connect: bool },
    Cancel,
}

impl Workspace {
    pub(super) fn client_editor_dialog(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(mut editor) = self.client_editor.take() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let mut remove = false;
        let title = match editor.scope {
            ClientEditorScope::Default => "全局默认客户端配置",
            ClientEditorScope::Global => "全局串流配置",
            ClientEditorScope::Device(_) => "设备客户端配置",
        };
        theme::dialog(
            ctx,
            "device-client-editor",
            &mut open,
            uu_i18n::text(title),
            egui::vec2(720., 610.),
        )
        .show(ctx, |ui| {
            if !editor.error.is_empty() {
                ui.colored_label(theme::palette(ui.visuals()).danger, &editor.error);
            }
            if editor.scope != ClientEditorScope::Default {
                ui.horizontal(|ui| {
                    theme::section_title(ui, uu_i18n::text("配置名称"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(theme::ghost_button(uu_i18n::text("编辑全局默认")).small())
                            .clicked()
                        {
                            editor = self.default_client_editor();
                        }
                    });
                });
            }
            if editor.scope == ClientEditorScope::Default {
                muted(
                    ui,
                    uu_i18n::text("未指定任何预设的设备使用全局默认；修改只影响下一次连接。"),
                );
            } else {
                ui.horizontal(|ui| {
                    let width =
                        (ui.available_width() - ui.spacing().item_spacing.x - 46.).max(120.);
                    theme::text_input(
                        ui,
                        &mut editor.value.name,
                        uu_i18n::text("例如：桌面 4K / 游戏 120 FPS"),
                        width,
                    );
                    let configs = match &editor.scope {
                        ClientEditorScope::Global => self.global_client_presets(),
                        ClientEditorScope::Device(id) => self
                            .book
                            .device(id)
                            .map_or(&[][..], |profile| profile.client_configs.as_slice()),
                        ClientEditorScope::Default => unreachable!(),
                    };
                    ui.add_enabled_ui(!configs.is_empty(), |ui| {
                        let response = crate::theme::Select::from_id_salt((
                            "client-config-name",
                            &editor.scope,
                        ))
                        .selected_text("")
                        .width(28.)
                        .show_ui(ui, |ui| {
                            for value in configs {
                                let duplicate = configs.iter().any(|c| {
                                    c.id != value.id && c.name.trim() == value.name.trim()
                                });
                                let short = value.id.get(..8).unwrap_or(&value.id);
                                let suffix = if configs
                                    .iter()
                                    .any(|c| c.id != value.id && c.id.starts_with(short))
                                {
                                    value.id.as_str()
                                } else {
                                    short
                                };
                                let label = if duplicate {
                                    format!("{} · {}", value.name, suffix)
                                } else {
                                    value.name.clone()
                                };
                                if crate::theme::selectable_label(
                                    ui,
                                    editor.editing_id() == Some(value.id.as_str()),
                                    label,
                                )
                                .clicked()
                                {
                                    editor.load(value.clone());
                                    ui.close_menu();
                                }
                            }
                        })
                        .response
                        .on_hover_text(uu_i18n::text("配置选择"));
                        #[cfg(test)]
                        ui.ctx().data_mut(|d| {
                            d.insert_temp(
                                egui::Id::new("test-client-config-name-arrow"),
                                response.rect,
                            )
                        });
                        #[cfg(not(test))]
                        let _ = response;
                    });
                });
                muted(
                    ui,
                    uu_i18n::text("选择已有配置会加载其参数；输入新名称会用当前参数另存配置。"),
                );
                muted(
                    ui,
                    uu_i18n::text(if editor.scope == ClientEditorScope::Global {
                        "全局配置可供所有设备选择。修改只影响使用该配置的设备的下次连接。"
                    } else {
                        "仅用于这台设备，不改变本机共享设置和其它设备。"
                    }),
                );
            }
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt("device-client-fields")
                .max_height(
                    (ui.available_height() - 70.)
                        .max(80.)
                        .min((ctx.screen_rect().height() - 260.).max(80.)),
                )
                .show(ui, |ui| {
                    crate::settings_page::client_editor(
                        ui,
                        &mut editor.value.settings,
                        &mut editor.section,
                    );
                });
            ui.separator();
            ui.horizontal_top(|ui| {
                if editor.scope != ClientEditorScope::Default {
                    remove = ui
                        .add_enabled(
                            editor.editing_id().is_some(),
                            theme::danger_button(uu_i18n::text("删除")),
                        )
                        .clicked();
                }
                theme::dialog_actions(ui, |ui| {
                    save = primary(ui, uu_i18n::text("保存配置")).clicked();
                    cancel = ui.add(theme::ghost_button(uu_i18n::text("取消"))).clicked();
                });
            });
        });
        if save {
            if editor.scope == ClientEditorScope::Default {
                actions.push(Action::SaveClientDefaults(editor.value.settings.clone()));
            } else {
                let result = self
                    .store
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("设备配置不可用")))
                    .and_then(|store| {
                        let settings = editor.value.settings.clone();
                        match &editor.scope {
                            ClientEditorScope::Global => store.save_global_client_preset(
                                editor.editing_id(),
                                &editor.value.name,
                                settings,
                            ),
                            ClientEditorScope::Device(device) => store.save_named_client_config(
                                device,
                                editor.editing_id(),
                                &editor.value.name,
                                settings,
                            ),
                            ClientEditorScope::Default => unreachable!(),
                        }
                    });
                match result {
                    Ok(_) => {
                        let scope = self.device_scope();
                        self.feedback.success(
                            scope,
                            uu_i18n::text(if editor.scope == ClientEditorScope::Global {
                                "全局串流配置已保存；所有设备都可选择。"
                            } else {
                                "设备配置已保存；下次连接生效"
                            }),
                        );
                        self.refresh();
                    }
                    Err(e) => {
                        editor.error = uu_i18n::format!("无法保存：{e:#}");
                        self.client_editor = Some(editor);
                    }
                }
            }
        } else if remove {
            let result = self
                .store
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("设备配置不可用")))
                .and_then(|store| {
                    let id = editor
                        .editing_id()
                        .expect("delete requires a selected preset");
                    match &editor.scope {
                        ClientEditorScope::Global => store.remove_global_client_preset(id),
                        ClientEditorScope::Device(device) => store.remove_client_config(device, id),
                        ClientEditorScope::Default => unreachable!(),
                    }
                });
            match result {
                Ok(()) => {
                    self.feedback.success(
                        self.device_scope(),
                        uu_i18n::text("配置已删除；当前连接不受影响。"),
                    );
                    self.refresh();
                }
                Err(e) => {
                    editor.error = uu_i18n::format!("无法删除配置：{e:#}");
                    self.client_editor = Some(editor);
                }
            }
        } else if open && !cancel {
            self.client_editor = Some(editor);
        }
    }

    pub(super) fn device_editor_dialog(
        &mut self,
        ctx: &egui::Context,
        info: &Info,
        actions: &mut Vec<Action>,
    ) {
        #[cfg(windows)]
        let connection_dialog_open = self.background_service.servers_dialog_open();
        #[cfg(not(windows))]
        let connection_dialog_open = self.servers.is_open();
        if self.route.page == Page::Devices && self.editor.is_none() && !connection_dialog_open {
            self.editor = self.suspended_editor.take();
            if let Some(editor) = self
                .editor
                .as_mut()
                .filter(|editor| editor.kind.needs_account() && editor.service.is_empty())
            {
                if self.book.services.len() == 1 {
                    editor.service = self.book.services[0].id.clone();
                }
            }
        }
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let mut open = true;
        let mut choice = None;
        let title = if editor.profile.is_none() {
            uu_i18n::text("添加设备")
        } else if editor.route.is_some() {
            uu_i18n::text("修改连接地址")
        } else {
            uu_i18n::text("添加连接地址")
        };
        theme::dialog(ctx, "device-editor", &mut open, title, egui::vec2(520., 430.))
            .default_height(0.)
            .show(ctx, |ui| {
                theme::dialog_body(ui, |ui| {
                    choice = self.device_form(ui, info, &mut editor);
                })
            });
        match choice {
            Some(DeviceChoice::Servers) => {
                self.device_picker.reset();
                self.suspended_editor = Some(editor);
                actions.push(Action::OpenConnectionServices);
            }
            Some(DeviceChoice::Assistance { connect }) => {
                match self.finish_assistance_editor(&editor, connect) {
                    Ok(Some(target)) => actions.push(Action::OpenPrepared(target)),
                    Ok(None) => self
                        .feedback
                        .success(self.device_scope(), uu_i18n::text("协助设备已保存。")),
                    Err(error) => {
                        editor.error = format!("{error:#}");
                        self.editor = Some(editor);
                    }
                }
            }
            Some(DeviceChoice::Save { connect }) => match self.save_device(editor.clone()) {
                Ok(id) => {
                    if connect {
                        actions.push(Action::Open(id, LaunchConfig::Selected));
                    }
                    self.device_picker.reset();
                }
                Err(e) => {
                    editor.error = uu_i18n::format!("无法保存设备：{e:#}");
                    self.editor = Some(editor);
                }
            },
            None if open => self.editor = Some(editor),
            None | Some(DeviceChoice::Cancel) => self.device_picker.reset(),
        }
    }

    fn device_form(
        &mut self,
        ui: &mut egui::Ui,
        info: &Info,
        editor: &mut DeviceEditor,
    ) -> Option<DeviceChoice> {
        let mut choice = None;
        if !editor.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &editor.error);
        }
        if editor.profile.is_none() {
            field(
                ui,
                uu_i18n::text("设备名称（可选）"),
                &mut editor.name,
                uu_i18n::text("例如：工作电脑"),
            );
        }
        ui.add_space(4.);
        theme::section_title(ui, uu_i18n::text("连接方式"));
        let previous = (editor.kind, editor.provider.clone());
        ui.horizontal_wrapped(|ui| {
            crate::theme::tab_value(
                ui,
                &mut editor.kind,
                RouteKind::Ip,
                uu_i18n::text("IP 直连"),
            );
            crate::theme::tab_value(ui, &mut editor.kind, RouteKind::Tailscale, "Tailscale");
            crate::theme::tab_value(
                ui,
                &mut editor.kind,
                RouteKind::Community,
                uu_i18n::text("社区网络"),
            );
            for provider in &info.providers {
                if crate::theme::selectable_tab(
                    ui,
                    editor.kind == RouteKind::Plugin && editor.provider == provider.id,
                    provider.name,
                )
                .clicked()
                {
                    editor.kind = RouteKind::Plugin;
                    editor.provider = provider.id.into();
                }
            }
            crate::theme::tab_value(
                ui,
                &mut editor.kind,
                RouteKind::Account,
                uu_i18n::text("TURN服务器"),
            );
            crate::theme::tab_value(
                ui,
                &mut editor.kind,
                RouteKind::Assistance,
                uu_i18n::text("远程协助"),
            );
        });
        if previous != (editor.kind, editor.provider.clone()) {
            self.tailnet_picker = Default::default();
            editor.tailnet = Default::default();
            editor.device.clear();
            editor.assist_id.clear();
            editor.assist_password = Default::default();
            editor.assist_address = None;
            self.device_picker.reset();
        }
        ui.add_space(12.);
        match editor.kind {
            RouteKind::Tailscale => self.tailnet_picker.picker(ui, self.service_config.as_ref(),
                &mut editor.tailnet, &mut editor.port),
            RouteKind::Ip => {
                ui.label(uu_i18n::text("对方电脑 IP 地址"));
                let address = theme::text_input(
                    ui,
                    &mut editor.address,
                    uu_i18n::text("IPv4 或 IPv6，例如 192.168.1.100、2001:db8::10"),
                    f32::INFINITY,
                );
                if address.lost_focus() {
                    editor.separate_port();
                }
                ui.add_space(6.);
                ui.horizontal_wrapped(|ui| {
                    ui.label(uu_i18n::text("服务端口 · TCP"));
                    theme::number_input(
                        ui,
                        egui::DragValue::new(&mut editor.port).range(1..=65535),
                    );
                });
                muted(
                    ui,
                    uu_i18n::text(
                        "支持 IPv4、IPv6 和主机名。也可粘贴完整地址，例如 [2001:db8::10]:48998。",
                    ),
                );
            }
            RouteKind::Plugin => {
                if self
                    .providers
                    .iter()
                    .any(|provider| provider.id == editor.provider)
                {
                    field(
                        ui,
                        uu_i18n::text("目标设备编号"),
                        &mut editor.device,
                        uu_i18n::text("由连接插件提供的设备标识"),
                    );
                } else {
                    ui.weak(uu_i18n::text("请选择可用连接方式"));
                }
            }
            RouteKind::Account | RouteKind::Assistance => {
                let before_service = editor.service.clone();
                ui.label(uu_i18n::text("连接服务器"));
                if theme::field_with_action(
                    ui,
                    uu_i18n::text("添加服务器"),
                    true,
                    |ui, width| {
                        let label = self
                            .book
                            .services
                            .iter()
                            .find(|service| service.id == editor.service)
                            .map(|service| self.servers.labels().display_name(&service.address))
                            .unwrap_or_else(|| {
                                uu_i18n::text(if self.book.services.is_empty() {
                                    "请先添加服务器"
                                } else {
                                    "请选择服务器"
                                })
                                .into()
                            });
                        crate::theme::Select::from_id_salt("route-service")
                            .selected_text(label)
                            .width(width)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for service in &self.book.services {
                                    crate::theme::selectable_value(
                                        ui,
                                        &mut editor.service,
                                        service.id.clone(),
                                        self.servers.labels().display_name(&service.address),
                                    );
                                }
                            });
                    },
                )
                .clicked()
                {
                    choice = Some(DeviceChoice::Servers);
                }
                let selected = self
                    .book
                    .services
                    .iter()
                    .find(|service| service.id == editor.service)
                    .cloned();
                if before_service != editor.service {
                    editor.device.clear();
                    editor.assist_id.clear();
                    editor.assist_password = Default::default();
                    self.device_picker.reset();
                }
                ui.add_space(8.);
                if editor.kind == RouteKind::Assistance {
                    let active = selected.as_ref().map(|service| service.address.clone());
                    if editor.assist_address.is_some() && editor.assist_address != active {
                        editor.assist_password = Default::default();
                    }
                    editor.assist_address = active;
                    assistance::destination_fields(ui, editor);
                    if editor.assist_password.is_empty() {
                        self.assistance_request.show(ui, selected.as_ref(), &editor.assist_id);
                        ui.weak(uu_i18n::text("可将对方复制的 ID 和密码一起粘贴到任一输入框。"));
                    }
                    if editor.profile.is_none() {
                        theme::switch(
                            ui,
                            &mut editor.remember_assist,
                            uu_i18n::text("保存到设备列表"),
                        );
                    }
                    if editor.profile.is_some() || editor.remember_assist {
                        ui.weak(uu_i18n::text(
                            "只记住服务器和对方的协助 ID，下次点设备时输入临时密码。",
                        ));
                    }
                } else {
                    editor.assist_password = Default::default();
                    ui.label(uu_i18n::text("目标设备"));
                    if let Some(name) =
                        self.device_picker
                            .show(ui, selected.as_ref(), &mut editor.device)
                    {
                        if editor.name.trim().is_empty() {
                            editor.name = name;
                        }
                    }
                }
            }
            RouteKind::Community => {
                ui.label(uu_i18n::text("对方的社区设备码"));
                ui.add(
                    egui::TextEdit::multiline(&mut editor.device)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .char_limit(16 * 1024)
                        .hint_text(uu_i18n::text("粘贴被控电脑复制的社区设备码")),
                );
                crate::connection_service_ui::community::bootstrap_location(
                    ui,
                    self.service_config.as_ref(),
                );
            }
            _ => {
                ui.weak(uu_i18n::text("此连接方式需要安装所属插件后编辑"));
            }
        }
        if editor.kind == RouteKind::Assistance {
            ui.separator();
            theme::dialog_actions(ui, |ui| {
                let has_target = self.book.service(&editor.service).is_ok()
                    && uu_core::internet::assistance_code::target(&editor.assist_id).is_some();
                if ui
                    .add_enabled(
                        has_target && uu_core::internet::assistance_code::is_password(&editor.assist_password),
                        theme::primary_button(uu_i18n::text("开始远程协助")),
                    )
                    .clicked()
                {
                    choice = Some(DeviceChoice::Assistance { connect: true });
                }
                if editor.profile.is_some() || editor.remember_assist {
                    if ui
                        .add_enabled(has_target, theme::secondary_button(uu_i18n::text("仅保存")))
                        .clicked()
                    {
                        choice = Some(DeviceChoice::Assistance { connect: false });
                    }
                }
                if ui.add(theme::ghost_button(uu_i18n::text("取消"))).clicked() {
                    choice = Some(DeviceChoice::Cancel);
                }
            });
            return choice;
        }
        if editor.kind != RouteKind::Tailscale {
            muted(ui, uu_i18n::text("首次连接时确认设备身份，以后不再重复配对。"));
        }
        ui.separator();
        let ready = match editor.kind {
            RouteKind::Ip => true,
            RouteKind::Tailscale => editor.tailnet.destination(editor.port).is_some(),
            RouteKind::Community => !editor.device.trim().is_empty(),
            RouteKind::Plugin => self
                .providers
                .iter()
                .any(|provider| provider.id == editor.provider),
            RouteKind::Account => self.device_picker.valid(
                self.book
                    .services
                    .iter()
                    .find(|service| service.id == editor.service),
                &editor.device,
            ),
            RouteKind::Assistance | RouteKind::Unavailable => false,
        };
        theme::dialog_actions(ui, |ui| {
            if ui
                .add_enabled(ready, theme::primary_button(uu_i18n::text("保存并连接")))
                .clicked()
            {
                choice = Some(DeviceChoice::Save { connect: true });
            }
            if ui
                .add_enabled(
                    ready,
                    crate::theme::secondary_button(uu_i18n::text("仅保存")),
                )
                .clicked()
            {
                choice = Some(DeviceChoice::Save { connect: false });
            }
            if ui.add(theme::ghost_button(uu_i18n::text("取消"))).clicked() {
                choice = Some(DeviceChoice::Cancel);
            }
        });

        choice
    }
}

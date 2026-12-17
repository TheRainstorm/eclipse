//! Account network controls. Each mutation targets the network shown in the header.
use crate::theme;
use eframe::egui;
use uu_core::internet::accounts::{
    valid_new_password, AccountView, Action, DeviceView, Permissions, Role, View,
    PASSWORD_LENGTH_HELP,
};
use uu_i18n::text;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Devices,
    Zones,
    Exceptions,
    Account,
}

#[derive(Default)]
pub(super) struct Network {
    page: Page,
    owner: String,
    new_zone: String,
    within: bool,
    from: String,
    to: String,
    invite_id: String,
    invite_name: String,
    invite_zone: String,
    device_source: String,
    device_target: String,
    account: Option<AccountForm>,
    confirm: Option<(String, Action)>,
    transfer: Option<TransferForm>,
}

struct AccountForm {
    email: String,
    create: bool,
    admin: bool,
    enabled: bool,
    permissions: Permissions,
    password: Zeroizing<String>,
}

struct TransferForm {
    device: String,
    source: String,
    target: String,
    name: String,
    zone: String,
}

fn transfer_targets<'a>(
    view: &'a View,
    source: &'a str,
) -> impl Iterator<Item = &'a AccountView> + 'a {
    view.accounts
        .iter()
        .filter(move |a| a.enabled && a.permissions.enroll && a.email != source)
}

impl TransferForm {
    fn new(device: &DeviceView) -> Self {
        Self {
            device: device.device.clone(),
            source: device.email.clone(),
            target: String::new(),
            name: device.name.clone(),
            zone: String::new(),
        }
    }

    fn action(&self, view: &View) -> Option<Action> {
        let name = self.name.trim();
        if view.role != Role::Admin
            || !view
                .devices
                .iter()
                .any(|d| d.revoked && d.device == self.device && d.email == self.source)
            || !transfer_targets(view, &self.source).any(|a| a.email == self.target)
            || !view
                .zones
                .iter()
                .any(|z| z.email == self.target && z.zone == self.zone)
            || name.is_empty()
            || name.chars().count() > 64
            || name.chars().any(char::is_control)
        {
            return None;
        }
        Some(Action::TransferDevice {
            device: self.device.clone(),
            source_email: self.source.clone(),
            target_email: self.target.clone(),
            name: name.into(),
            zone: self.zone.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::internet::accounts::ZoneView;

    #[test]
    fn transfer_needs_a_current_revoked_device_and_an_explicit_eligible_destination() {
        let source = "source@example.test";
        let target = "target@example.test";
        let device = DeviceView {
            device: "a".repeat(64),
            email: source.into(),
            name: String::new(),
            zone: String::new(),
            revoked: true,
            pending: false,
        };
        let account = |email: &str, enabled, enroll| AccountView {
            email: email.into(),
            enabled,
            role: Role::Member,
            permissions: Permissions {
                enroll,
                ..Permissions::default()
            },
        };
        let mut view = View {
            email: source.into(),
            role: Role::Admin,
            accounts: vec![
                account(source, true, true),
                account(target, true, true),
                account("inactive@example.test", false, true),
                account("blocked@example.test", true, false),
            ],
            zones: vec![ZoneView {
                email: target.into(),
                zone: "studio".into(),
                within: false,
            }],
            devices: vec![device.clone()],
            zone_rules: vec![],
            grants: vec![],
        };
        assert_eq!(
            transfer_targets(&view, source)
                .map(|a| a.email.as_str())
                .collect::<Vec<_>>(),
            vec![target]
        );
        let mut form = TransferForm::new(&device);
        assert!(form.action(&view).is_none());
        form.target = target.into();
        form.zone = "studio".into();
        assert!(form.action(&view).is_none());
        form.name = "  Same workstation  ".into();
        assert!(
            matches!(form.action(&view), Some(ref action) if matches!(action,
                Action::TransferDevice { device: id, source_email, target_email, name, zone }
                    if id == &device.device && source_email == source && target_email == target
                        && name == "Same workstation" && zone == "studio"
            ))
        );
        view.role = Role::Member;
        assert!(form.action(&view).is_none());
        view.role = Role::Admin;
        view.devices[0].revoked = false;
        assert!(form.action(&view).is_none());
    }

    #[test]
    fn confirmation_stays_visible_below_a_scrolled_account_list() {
        let email = "owner@example.test";
        let view = View {
            email: email.into(), role: Role::Admin,
            accounts: vec![uu_core::internet::accounts::AccountView {
                email: email.into(), role: Role::Admin, permissions: Permissions::default(), enabled: true,
            }],
            devices: vec![], zones: vec![], zone_rules: vec![], grants: vec![],
        };
        let target = "test network";
        let mut network = Network {
            owner: email.into(),
            confirm: Some((target.into(), Action::DeleteZone { email: email.into(), zone: "fixture".into() })),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(490.0, 280.0));
        let mut output = Vec::new();
        for _ in 0..2 {
            output = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                        ui.add_space(400.0);
                        assert!(network.show(ui, &view).is_none());
                    });
                });
            }).shapes;
        }
        for value in [target, text("确认"), text("取消")] {
            assert!(output.iter().any(|clipped| matches!(&clipped.shape, egui::Shape::Text(label) if
                label.galley.text() == value && screen.contains(label.pos) && clipped.clip_rect.contains(label.pos)
            )), "missing visible label {value}");
        }
    }
}

fn pick(
    ui: &mut egui::Ui,
    id: &str,
    label: &str,
    value: &mut String,
    options: impl Iterator<Item = (String, String)>,
) {
    let options: Vec<_> = options.collect();
    let selected = options
        .iter()
        .find(|(key, _)| key == value)
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| text("请选择").to_owned());
    ui.horizontal_wrapped(|ui| {
        ui.label(text(label));
        theme::Select::from_id_salt(id)
            .selected_text(selected)
            .show_ui(ui, |ui| {
                for (key, name) in options {
                    theme::selectable_value(ui, value, key, name);
                }
            });
    });
}

impl Network {
    pub(super) fn select_owner(&mut self, owner: String) {
        *self = Self {
            owner,
            ..Default::default()
        };
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, view: &View) -> Option<Action> {
        if self.owner != view.email && !view.accounts.iter().any(|a| a.email == self.owner) {
            self.select_owner(view.email.clone());
        }
        let admin = matches!(view.role, Role::Admin);
        let mut action = ui
            .add_enabled_ui(self.confirm.is_none() && self.transfer.is_none(), |ui| {
                if admin && view.accounts.len() > 1 {
                    ui.horizontal_wrapped(|ui| {
                        let previous = self.owner.clone();
                        pick(
                            ui,
                            "network-owner",
                            "设备网络",
                            &mut self.owner,
                            view.accounts
                                .iter()
                                .map(|a| (a.email.clone(), a.email.clone())),
                        );
                        if self.owner != previous {
                            self.select_owner(self.owner.clone());
                        }
                    });
                }
                let mut action = None;
                let count = view.devices.iter().filter(|d| d.email == self.owner && !d.revoked).count();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.;
                    theme::tab_value(ui, &mut self.page, Page::Devices, format!("{}  {count}", text("设备")));
                    theme::tab_value(ui, &mut self.page, Page::Zones, text("区域与互联"));
                    theme::tab_value(ui, &mut self.page, Page::Exceptions, text("设备例外"));
                    theme::tab_value(ui, &mut self.page, Page::Account, text("账号"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if uu_plugin_sdk::ui::icon_button(ui, uu_plugin_sdk::ui::Icon::Refresh, text("刷新")).clicked() {
                            action = Some(Action::List);
                        }
                    });
                });
                ui.add_space(3.);
                theme::card(ui.visuals()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    match self.page {
                        Page::Devices => self.devices(ui, view, admin, &mut action),
                        Page::Zones => self.zones(ui, view, &mut action),
                        Page::Exceptions => self.grants(ui, view, &mut action),
                        Page::Account => self.account_controls(ui, view, admin, &mut action),
                    }
                });
                action
            })
            .inner;
        if let Some((label, _)) = &self.confirm {
            let mut confirm = false;
            let mut cancel = false;
            let mut open = true;
            let enabled = ui.is_enabled();
            crate::ui::back::window(ui.ctx(), ui.id().with("account-network-confirm"), text("确认操作"), &mut open)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.set_max_width(440.0);
                    ui.add(egui::Label::new(egui::RichText::new(label).strong()).wrap());
                    ui.add_space(8.0);
                    ui.add_enabled_ui(enabled, |ui| {
                        ui.horizontal(|ui| {
                            cancel = ui.add(theme::secondary_button(text("取消"))).clicked();
                            confirm = ui.add(theme::danger_button(text("确认"))).clicked();
                        });
                    });
                });
            if confirm {
                action = self.confirm.take().map(|(_, a)| a);
            }
            if cancel || !open {
                self.confirm = None;
            }
        } else if self.transfer.is_some() {
            action = self.transfer_window(ui, view);
        }
        action
    }

    fn transfer_window(&mut self, ui: &egui::Ui, view: &View) -> Option<Action> {
        let form = self.transfer.as_mut()?;
        let title = text("转移到指定账号");
        let mut action = None;
        let mut cancel = false;
        let mut open = true;
        let enabled = ui.is_enabled();
        crate::ui::back::window(ui.ctx(), ui.id().with("account-network-transfer"), title, &mut open)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .vscroll(true)
            .show(ui.ctx(), |ui| {
                ui.set_width(
                    400.0_f32
                        .min(ui.ctx().screen_rect().width() - 48.0)
                        .max(140.0),
                );
                ui.add(egui::Label::new(egui::RichText::new(&form.device).monospace()).wrap());
                ui.label(uu_i18n::format!("原账号 {}", form.source));
                ui.add_enabled_ui(enabled, |ui| {
                    let previous = form.target.clone();
                    pick(
                        ui,
                        "transfer-account",
                        "目标账号",
                        &mut form.target,
                        transfer_targets(view, &form.source)
                            .map(|a| (a.email.clone(), a.email.clone())),
                    );
                    if previous != form.target {
                        form.zone.clear();
                    }
                    pick(
                        ui,
                        "transfer-zone",
                        "加入区域",
                        &mut form.zone,
                        view.zones
                            .iter()
                            .filter(|z| z.email == form.target)
                            .map(|z| (z.zone.clone(), z.zone.clone())),
                    );
                    ui.label(text("设备名称"));
                    ui.add(
                        theme::Input::new(&mut form.name)
                            .char_limit(64)
                            .desired_width(f32::INFINITY),
                    );
                    ui.weak(text(
                        "只有持有原设备密钥的客户端能领取新凭据。旧凭据和原服务器放行规则不会恢复。",
                    ));
                    let request = form.action(view);
                    ui.horizontal_wrapped(|ui| {
                        cancel = ui.add(theme::secondary_button(text("取消"))).clicked();
                        if ui
                            .add_enabled(request.is_some(), theme::primary_button(text("确认转移")))
                            .clicked()
                        {
                            action = request;
                        }
                    });
                });
            });
        if cancel || !open || action.is_some() {
            self.transfer = None;
        }
        action
    }

    fn account_controls(
        &mut self,
        ui: &mut egui::Ui,
        view: &View,
        admin: bool,
        action: &mut Option<Action>,
    ) {
        theme::section_title(ui, text("账号设置"));
        if let Some(account) = view.accounts.iter().find(|a| a.email == self.owner) {
            ui.horizontal_wrapped(|ui| {
                ui.strong(&account.email);
                if account.enabled {
                    theme::pill(ui, text("已启用"), theme::Tone::Success);
                } else {
                    theme::pill(ui, text("已停用"), theme::Tone::Neutral);
                }
                if matches!(account.role, Role::Admin) { theme::pill(ui, text("管理员"), theme::Tone::Info); }
            });
        }
        ui.horizontal_wrapped(|ui| {
            if admin && ui.add(theme::primary_button(text("新建账号"))).clicked() {
                self.account = Some(AccountForm {
                    email: String::new(),
                    create: true,
                    admin: false,
                    enabled: true,
                    permissions: Permissions::default(),
                    password: Default::default(),
                });
            }
            if ui
                .add(theme::secondary_button(text(if admin {
                    "账号设置"
                } else {
                    "修改密码"
                })))
                .clicked()
            {
                if let Some(a) = view.accounts.iter().find(|a| a.email == self.owner) {
                    self.account = Some(AccountForm {
                        email: a.email.clone(),
                        create: false,
                        admin: matches!(a.role, Role::Admin),
                        enabled: a.enabled,
                        permissions: a.permissions.clone(),
                        password: Default::default(),
                    });
                }
            }
        });
        if let Some(form) = self.account.as_mut() {
            let mut close = false;
            theme::card(ui.visuals()).show(ui, |ui| {
                if form.create {
                    ui.label(text("新账号邮箱"));
                    ui.add(theme::Input::new(&mut form.email).desired_width(f32::INFINITY));
                } else {
                    ui.strong(&form.email);
                }
                ui.label(text("新密码"));
                let response = ui.add(theme::Input::new(&mut *form.password).password(true).desired_width(f32::INFINITY));
                super::clear_password_history(&response);
                let valid_password = valid_new_password(&form.password);
                if !valid_password {
                    ui.weak(text(PASSWORD_LENGTH_HELP));
                }
                if admin {
                    theme::compact_switch(ui, &mut form.admin, text("管理员"));
                    if !form.create {
                        theme::compact_switch(ui, &mut form.enabled, text("启用账号"));
                    }
                    ui.horizontal_wrapped(|ui| {
                        theme::compact_switch(ui, &mut form.permissions.enroll, text("允许设备入网"));
                        theme::compact_switch(ui, &mut form.permissions.connect, text("允许连接其它设备"));
                        theme::compact_switch(ui, &mut form.permissions.host, text("允许被连接"));
                    });
                }
                let role = if form.admin {
                    Role::Admin
                } else {
                    Role::Member
                };
                ui.horizontal_wrapped(|ui| {
                    if form.create {
                        if ui
                            .add_enabled(
                                !form.email.trim().is_empty() && valid_password,
                                theme::primary_button(text("创建账号")),
                            )
                            .clicked()
                        {
                            *action = Some(Action::CreateAccount {
                                email: form.email.trim().into(),
                                password: form.password.to_string(),
                                role,
                                permissions: form.permissions.clone(),
                            });
                            close = true;
                        }
                    } else {
                        if admin && ui.add(theme::primary_button(text("保存权限")).small()).clicked() {
                            *action = Some(Action::SetAccount {
                                email: form.email.clone(),
                                role,
                                permissions: form.permissions.clone(),
                                enabled: form.enabled,
                            });
                            close = true;
                        }
                        if ui
                            .add_enabled(
                                valid_password,
                                theme::secondary_button(text("保存新密码")),
                            )
                            .clicked()
                        {
                            *action = Some(Action::SetPassword {
                                email: form.email.clone(),
                                password: form.password.to_string(),
                            });
                            close = true;
                        }
                        if admin
                            && form.email != view.email
                            && ui.add(theme::danger_button(text("删除账号及网络")).small()).clicked()
                        {
                            self.confirm = Some((
                                format!("{} · {}", text("删除账号及网络"), form.email),
                                Action::DeleteAccount {
                                    email: form.email.clone(),
                                },
                            ));
                            close = true;
                        }
                    }
                    if ui.add(theme::secondary_button(text("取消")).small()).clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.account = None;
            }
        }
    }
    fn devices(
        &mut self,
        ui: &mut egui::Ui,
        view: &View,
        admin: bool,
        action: &mut Option<Action>,
    ) {
        let email = &self.owner;
        theme::section_title(ui, text("网络设备"));
        if !view.devices.iter().any(|d| &d.email == email && !d.revoked) {
            ui.weak(text("当前账号下还没有设备，可在下方预先批准设备入网。"));
        }
        let zones = || view.zones.iter().filter(|z| &z.email == email);
        for device in view
            .devices
            .iter()
            .filter(|d| &d.email == email && !d.revoked)
        {
            ui.push_id(&device.device, |ui| {
                use uu_plugin_sdk::ui::{self as icons, Icon};
                let wide = ui.available_width() >= 410.;
                let name = |ui: &mut egui::Ui| {
                    let palette = *theme::palette(ui.visuals());
                    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(22.), egui::Sense::hover());
                    icons::icon(ui.painter(), rect, Icon::Desktop, palette.accent);
                    let name_width = (ui.available_width() - 36.).max(32.);
                    ui.allocate_ui_with_layout(egui::vec2(name_width, 30.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_width(name_width);
                        ui.add(egui::Label::new(egui::RichText::new(&device.name).strong()).truncate())
                            .on_hover_text(&device.device);
                    });
                    if icons::icon_button(ui, Icon::Copy, text("复制 ID")).clicked() {
                        ui.ctx().copy_text(device.device.clone());
                    }
                };
                let mut actions = |ui: &mut egui::Ui| {
                    if device.pending {
                        theme::pill(ui, text("等待设备领取"), theme::Tone::Warning);
                        ui.weak(&device.zone);
                    } else {
                        let mut zone = device.zone.clone();
                        pick(ui, "device-zone", "区域", &mut zone, zones().map(|z| (z.zone.clone(), z.zone.clone())));
                        if zone != device.zone {
                            *action = Some(Action::MoveDevice { device: device.device.clone(), zone });
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        icons::icon_menu(ui, Icon::More, text("更多"), |ui| {
                            if theme::menu_action(ui, true, text("撤销设备")).clicked() {
                                self.confirm = Some((
                                    format!("{} · {}", text("撤销设备"), device.name),
                                    Action::RevokeDevice { device: device.device.clone() },
                                ));
                                ui.close_menu();
                            }
                        });
                    });
                };
                if wide {
                    ui.horizontal(|ui| {
                        let width = (ui.available_width() - 224.).max(136.);
                        ui.allocate_ui_with_layout(egui::vec2(width, 36.), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.set_width(width);
                            name(ui);
                        });
                        actions(ui);
                    });
                } else {
                    ui.horizontal(name);
                    ui.horizontal(&mut actions);
                }
            });
        }
        ui.separator();
        egui::CollapsingHeader::new(text("预先批准设备入网")).show(ui, |ui| {
            ui.label(text("对方的设备 ID"));
            ui.add(theme::Input::new(&mut self.invite_id).desired_width(f32::INFINITY));
            ui.label(text("设备名称"));
            ui.add(theme::Input::new(&mut self.invite_name).desired_width(f32::INFINITY));
            pick(
                ui,
                "invite-zone",
                "加入区域",
                &mut self.invite_zone,
                zones().map(|z| (z.zone.clone(), z.zone.clone())),
            );
            if ui
                .add_enabled(
                    !self.invite_id.trim().is_empty()
                        && !self.invite_name.trim().is_empty()
                        && !self.invite_zone.is_empty(),
                    theme::secondary_button(text("批准设备入网")),
                )
                .clicked()
            {
                *action = Some(Action::PermitDevice {
                    email: email.clone(),
                    device: self.invite_id.trim().into(),
                    name: self.invite_name.trim().into(),
                    zone: self.invite_zone.clone(),
                });
            }
        });
        self.revoked_devices(ui, view, admin);
    }

    fn revoked_devices(&mut self, ui: &mut egui::Ui, view: &View, admin: bool) {
        let owner = &self.owner;
        let orphaned = |device: &DeviceView| {
            admin && *owner == view.email && !view.accounts.iter().any(|a| a.email == device.email)
        };
        let devices = view
            .devices
            .iter()
            .filter(|d| d.revoked && (&d.email == owner || orphaned(d)));
        let count = devices.clone().count();
        if count == 0 {
            return;
        }
        egui::CollapsingHeader::new(format!("{} ({count})", text("已撤销设备")))
            .id_salt(("revoked-devices", owner))
            .show(ui, |ui| {
                ui.weak(text("撤销后保留原归属，防止设备自动重新入网。"));
                for device in devices {
                    theme::card(ui.visuals()).show(ui, |ui| {
                        if orphaned(device) {
                            ui.label(uu_i18n::format!("原账号 {}（已删除）", device.email));
                        }
                        ui.add(egui::Label::new(egui::RichText::new(&device.device).monospace()).wrap());
                        ui.horizontal_wrapped(|ui| {
                            if ui.add(theme::ghost_button(text("复制 ID")).small()).clicked() {
                                ui.ctx().copy_text(device.device.clone());
                            }
                            if admin && ui.add(theme::secondary_button(text("解除归属")).small()).clicked() {
                                self.confirm = Some((
                                    uu_i18n::format!("解除 {} 下设备 {} 的归属？\n此设备可凭原公钥重新入网，旧凭据仍然无效。", device.email, device.device),
                                    Action::ReleaseDevice {
                                        device: device.device.clone(),
                                        source_email: device.email.clone(),
                                    },
                                ));
                            }
                            if admin && ui.add_enabled(
                                transfer_targets(view, &device.email).next().is_some(),
                                egui::Button::new(text("转移到指定账号")),
                            ).on_disabled_hover_text(text("请选择另一个已启用且允许设备入网的账号。")).clicked() {
                                self.transfer = Some(TransferForm::new(device));
                            }
                        });
                    });
                }
            });
    }
    fn zones(&mut self, ui: &mut egui::Ui, view: &View, action: &mut Option<Action>) {
        let email = &self.owner;
        let zones = || view.zones.iter().filter(|z| &z.email == email);
        ui.separator();
        ui.strong(text("防火墙区域"));
        for z in zones() {
            ui.push_id(&z.zone, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&z.zone);
                    let mut within = z.within;
                    if theme::compact_switch(ui, &mut within, text("允许区内互联")).changed() {
                        *action = Some(Action::SetZone {
                            email: email.clone(),
                            zone: z.zone.clone(),
                            within,
                        });
                    }
                    if z.zone != "lan" && ui.add(theme::danger_button(text("删除区域")).small()).clicked() {
                        self.confirm = Some((
                            format!("{} · {}", text("删除区域"), z.zone),
                            Action::DeleteZone {
                                email: email.clone(),
                                zone: z.zone.clone(),
                            },
                        ));
                    }
                });
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.add(
                theme::Input::new(&mut self.new_zone)
                    .hint_text(text("新区域名称"))
                    .desired_width(140.),
            );
            theme::compact_switch(ui, &mut self.within, text("允许区内互联"));
            if ui
                .add_enabled(
                    !self.new_zone.trim().is_empty(),
                    theme::secondary_button(text("添加区域")),
                )
                .clicked()
            {
                *action = Some(Action::CreateZone {
                    email: email.clone(),
                    zone: self.new_zone.trim().into(),
                    within: self.within,
                });
            }
        });
        ui.separator();
        ui.strong(text("跨区域放行"));
        ui.weak(text("仅允许列出的发起方向。反向连接需要单独放行。"));
        for rule in view.zone_rules.iter().filter(|r| &r.email == email) {
            ui.horizontal(|ui| {
                ui.label(format!("{} → {}", rule.source, rule.target));
                if ui.add(theme::ghost_button(text("移除")).small()).clicked() {
                    *action = Some(Action::SetZoneRule {
                        email: email.clone(),
                        source: rule.source.clone(),
                        target: rule.target.clone(),
                        allow: false,
                    });
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            pick(
                ui,
                "source-zone",
                "发起区域",
                &mut self.from,
                zones().map(|z| (z.zone.clone(), z.zone.clone())),
            );
            pick(
                ui,
                "target-zone",
                "目标区域",
                &mut self.to,
                zones().map(|z| (z.zone.clone(), z.zone.clone())),
            );
            if ui
                .add_enabled(
                    !self.from.is_empty() && !self.to.is_empty() && self.from != self.to,
                    theme::secondary_button(text("添加放行规则")),
                )
                .clicked()
            {
                *action = Some(Action::SetZoneRule {
                    email: email.clone(),
                    source: self.from.clone(),
                    target: self.to.clone(),
                    allow: true,
                });
            }
        });
    }
    fn grants(&mut self, ui: &mut egui::Ui, view: &View, action: &mut Option<Action>) {
        let email = &self.owner;
        let devices = || {
            view.devices
                .iter()
                .filter(|d| &d.email == email && !d.revoked && !d.pending)
        };
        ui.separator();
        ui.strong(text("设备例外规则"));
        let label = |id: &str| {
            view.devices
                .iter()
                .find(|d| d.device == id)
                .map_or_else(|| id.to_owned(), |d| d.name.clone())
        };
        for grant in view
            .grants
            .iter()
            .filter(|g| devices().any(|d| d.device == g.target))
        {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "{} → {}",
                    label(&grant.source),
                    label(&grant.target)
                ));
                if ui.add(theme::ghost_button(text("移除")).small()).clicked() {
                    *action = Some(Action::SetDeviceGrant {
                        source: grant.source.clone(),
                        target: grant.target.clone(),
                        allow: false,
                    });
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(text("发起设备 ID"));
            ui.add(theme::Input::new(&mut self.device_source).desired_width(150.));
            pick(
                ui,
                "grant-target",
                "目标设备",
                &mut self.device_target,
                devices().map(|d| (d.device.clone(), d.name.clone())),
            );
            if ui
                .add_enabled(
                    !self.device_source.trim().is_empty()
                        && !self.device_target.is_empty()
                        && self.device_source.trim() != self.device_target,
                    theme::secondary_button(text("添加设备授权")),
                )
                .clicked()
            {
                *action = Some(Action::SetDeviceGrant {
                    source: self.device_source.trim().into(),
                    target: self.device_target.clone(),
                    allow: true,
                });
            }
        });
    }
}

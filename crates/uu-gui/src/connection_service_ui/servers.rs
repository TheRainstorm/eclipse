//! One server list owns enrollment, local aliases and each endpoint's directory.
use super::{Directory, Join, Labels};
use eframe::egui;
use uu_core::{internet::enrollment::ExistingService, Config};
use uu_i18n::text;
use uu_plugin_sdk::ui::{icon_button, Icon};
mod editor;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Server {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) address: String,
    pub(crate) host_enabled: bool,
    pub(crate) insecure_skip_verify: bool,
}
impl Server {
    fn existing(&self) -> ExistingService {
        ExistingService { address: self.address.clone(), name: self.name.clone() }
    }
}

impl From<&uu_core::device_book::Service> for Server {
    fn from(service: &uu_core::device_book::Service) -> Self {
        Self {
            id: service.id.clone(),
            name: service.name.clone(),
            address: service.address.clone(),
            host_enabled: service.host_enabled,
            insecure_skip_verify: service.insecure_skip_verify,
        }
    }
}
pub(crate) enum ServerAction {
    SetEnabled { id: String, enabled: bool },
    SetVerification { id: String, insecure_skip_verify: bool },
    Remove { id: String },
}
struct AliasDraft {
    value: String,
    baseline: String,
    saving: Option<(u64, String)>,
}

fn public_server_address(address: &str) -> Option<String> {
    let url = url::Url::parse(address).ok()?;
    (url.scheme() == "wss" && url.host().is_some()
        && url.username().is_empty() && url.password().is_none())
        .then(|| url.origin().ascii_serialization())
}
impl AliasDraft {
    fn sync(&mut self, saved: &str, generation: u64, ready: bool) {
        if let Some((before, submitted)) = &self.saving {
            if generation > *before {
                if self.value.trim() == submitted.trim() {
                    self.value = saved.into();
                }
                self.baseline = saved.into();
                self.saving = None;
            } else if ready {
                self.saving = None;
            }
        }
        if self.value == self.baseline && self.baseline != saved {
            self.value = saved.into();
            self.baseline = saved.into();
        }
    }
    fn dirty(&self, saved: &str) -> bool {
        self.value.trim() != saved
    }
}
#[derive(Default)]
pub(crate) struct Servers {
    join: Join,
    assistance: super::assistance::Assistance,
    browser_links:super::browser_link::Links,
    directory: Directory,
    labels: Labels,
    editor: Option<editor::Editor>,
    editor_error: String,
    pending_alias: Option<(String, String)>,
    open: Option<crate::sessions::StreamTarget>,
    config_changed: bool,
}
impl Servers {
    pub(crate) fn is_open(&self) -> bool {
        self.editor.is_some() || self.join.is_open() || self.browser_links.is_open()
    }
    #[cfg(test)]
    pub(crate) fn fixture() -> (Self, Vec<Server>) {
        use uu_core::device_book::{Book, Service};
        let mut state = Self::default();
        let mut book = Book::default();
        let mut rows = Vec::new();
        let mut entries = std::collections::HashMap::new();
        let mut names = super::Names::new();
        for (index, network_name, remote) in
            [(1, "我的设备", "笔记本电脑"), (2, "工作设备", "办公室电脑")]
        {
            let device_id = format!("{index:064x}");
            let address = format!("wss://203.0.113.10:9443/v1/signal?account={device_id}");
            let service = Service {
                id: uuid::Uuid::new_v4().to_string(),
                name: network_name.into(),
                address: address.clone(),
                token_file: "fixture-unused-token".into(),
                certificate: None,
                insecure_skip_verify: false,
                host_enabled: true,
                published_name: device_id.clone(),
            };
            let mut row = Server::from(&service);
            row.id = uuid::Uuid::new_v4().to_string();
            entries.insert(
                service.id.clone(),
                Ok(vec![
                    uu_core::internet::self_hosted::Device {
                        device: device_id.clone(),
                        name: "本机（不应显示）".into(),
                    },
                    uu_core::internet::self_hosted::Device {
                        device: format!("{:064x}", index + 10),
                        name: remote.into(),
                    },
                ]),
            );
            if index == 1 {
                names.insert(super::address_key(&address), "家里的服务器".into());
            }
            book.services.push(service);
            rows.push(row);
        }
        state.directory.seed_fixture(book, entries);
        state.labels = Labels::fixture(names);
        (state, rows)
    }
    #[cfg(test)]
    pub(crate) fn generated_editor(&mut self, row: &Server) {
        self.editor = Some(editor::Editor::new(row, self.labels.alias(&row.address)));
    }
    #[cfg(test)]
    pub(crate) fn generated_assistance(&mut self, address: &str) {
        self.assistance.generated(address);
    }
    pub(crate) fn poll(&mut self, ctx: &egui::Context, config: Option<&Config>) {
        #[cfg(windows)]
        self.join.bind_config(config, ctx);
        self.join.poll(ctx);
        self.labels.poll(ctx, config);
        if let Some(address) = self.join.take_replaced() {
            if let Some(editor) = self.editor.take() {
                let alias = editor.alias.value.trim().to_owned();
                if alias != self.labels.alias(&address) {
                    self.pending_alias = Some((address, alias));
                }
            }
            self.verification_changed();
        }
        if let Some(config) = config.filter(|_| self.labels.ready()) {
            if let Some((address, alias)) = self.pending_alias.take() {
                self.labels.save(ctx, config, address, alias);
            }
        }
        if let Some(target) = self.directory.take_open() {
            self.open = Some(target);
        }
    }
    pub(crate) fn take_changed(&mut self) -> bool {
        let joined = self.join.take_changed();
        if joined {
            self.directory.reset();
        }
        self.config_changed |= joined;
        self.labels.take_changed() || joined
    }
    pub(crate) fn take_config_changed(&mut self) -> bool {
        std::mem::take(&mut self.config_changed)
    }
    pub(crate) fn take_open(&mut self) -> Option<crate::sessions::StreamTarget> {
        self.open.take().or_else(|| self.directory.take_open())
    }
    pub(crate) fn refresh_directory(&mut self) {
        self.directory.reset();
    }
    pub(crate) fn verification_changed(&mut self) {
        self.directory.reset();
        self.assistance = Default::default();
        self.browser_links=Default::default();
    }
    pub(crate) fn join_mut(&mut self) -> &mut Join {
        &mut self.join
    }
    pub(crate) fn labels(&self) -> &Labels {
        &self.labels
    }
    pub(crate) fn labels_mut(&mut self) -> &mut Labels {
        &mut self.labels
    }
    pub(crate) fn dialogs(&mut self, ctx: &egui::Context, config: Option<&Config>) {
        self.assistance.finish_frame();
        self.join.show(ctx, config);
        self.browser_links.show(ctx, config);
    }
    pub(crate) fn assistance_dashboard(
        &mut self, ui: &mut egui::Ui, config: Option<&Config>,
        endpoints: &[uu_core::host_runtime::EndpointSnapshot],
    ) {
        self.assistance.dashboard(ui, config, endpoints, self.labels.names(), &mut self.browser_links);
    }
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        servers: &[Server],
        enabled: bool,
    ) -> Option<ServerAction> {
        self.poll(ui.ctx(), config);
        let mut action = None;
        let editing = self.is_open();
        let can_change = enabled && !editing && self.pending_alias.is_none();
        use crate::theme;
        theme::card(ui.visuals()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_title(ui, uu_i18n::text("TURN 服务器"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            can_change && config.is_some(),
                            crate::theme::primary_button(format!(
                                "＋ {}",
                                uu_i18n::text("添加服务器")
                            )),
                        )
                        .clicked()
                    {
                        self.join.open();
                    }
                });
            });
            self.join.status(ui);
            if !self.labels.error.is_empty() {
                ui.colored_label(
                    crate::theme::palette(ui.visuals()).danger,
                    &self.labels.error,
                );
            }
            if !self.editor_error.is_empty() {
                ui.colored_label(theme::palette(ui.visuals()).danger, &self.editor_error);
            }
            if servers.is_empty() {
                ui.weak(uu_i18n::text(
                    "使用账号加入设备网络，按账号网络权限发现可连接设备。",
                ));
            }
            for server in servers {
                ui.push_id(&server.id, |ui| {
                    ui.add_space(5.);
                    ui.separator();
                    if let Some(request) = self.row(ui, config, server, can_change) {
                        action = Some(request);
                    }
                    if let Some(target) = self.directory.show_service(ui, config, &server.address) {
                        self.open = Some(target);
                    }
                });
            }
        });
        self.edit_dialog(ui.ctx(), config, servers, enabled).or(action)
    }

    fn row(
        &mut self,
        ui: &mut egui::Ui,
        config: Option<&Config>,
        server: &Server,
        enabled: bool,
    ) -> Option<ServerAction> {
        use crate::theme;
        let mut action = None;
        let alias = self.labels.display_name(&server.address);
        let origin = public_server_address(&server.address);
        // Lay out actions first. Long labels can only use the remaining
        // space, with the account below the alias on narrow windows.
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 44.),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                let mut host_enabled = server.host_enabled;
                let switched = ui
                    .add_enabled_ui(enabled, |ui| {
                        theme::compact_switch(ui, &mut host_enabled, text("启用"))
                    })
                    .inner
                    .on_hover_text(text("允许本机通过此服务器接受连接"));
                if switched.changed() {
                    action = Some(ServerAction::SetEnabled {
                        id: server.id.clone(),
                        enabled: host_enabled,
                    });
                }
                let edit = ui
                    .add_enabled_ui(enabled && self.labels.ready(), |ui| {
                        icon_button(ui, Icon::Edit, text("编辑服务器"))
                    })
                    .inner;
                let manage = ui
                    .add_enabled_ui(enabled && config.is_some(), |ui| {
                        icon_button(ui, Icon::Settings, text("管理账号网络"))
                    })
                    .inner;
                #[cfg(test)]
                ui.ctx().data_mut(|d| {
                    d.insert_temp(egui::Id::new(("turn-edit", &server.id)), edit.rect);
                    d.insert_temp(egui::Id::new(("turn-manage", &server.id)), manage.rect);
                    d.insert_temp(egui::Id::new(("turn-enable", &server.id)), switched.rect);
                });
                if edit.clicked() {
                    self.editor_error.clear();
                    self.editor = Some(editor::Editor::new(
                        server,
                        self.labels.alias(&server.address),
                    ));
                }
                if manage.clicked() {
                    self.join.open_account(config, &server.address);
                }
                if ui
                    .add_enabled(
                        enabled && config.is_some() && origin.is_some(),
                        theme::secondary_button(text("登录")).small(),
                    )
                    .on_hover_text(text("重新登录或更换账号"))
                    .clicked()
                {
                    if let Some(origin) = &origin {
                        self.join.open_login(
                            server.existing(),
                            origin.clone(),
                            server.name.clone(),
                            false,
                        );
                    }
                }
                ui.add_space(8.);
                let width = ui.available_width().max(100.);
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 40.),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        let title = egui::RichText::new(&alias).font(theme::bold_font(ui, 15.));
                        let name = |ui: &mut egui::Ui| {
                            ui.add(egui::Label::new(title.clone()).truncate())
                                .on_hover_text(origin.as_deref().unwrap_or(&alias));
                        };
                        let account = |ui: &mut egui::Ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&server.name)
                                        .color(theme::palette(ui.visuals()).muted),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&server.name);
                        };
                        if width >= 354. {
                            let first = (width * 0.46).clamp(148., 310.);
                            for (w, header) in [
                                (first, true),
                                (width - first - ui.spacing().item_spacing.x, false),
                            ] {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(w, 40.),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_width(w);
                                        if header {
                                            name(ui);
                                        } else {
                                            account(ui);
                                        }
                                    },
                                );
                            }
                        } else {
                            ui.vertical(|ui| {
                                ui.set_width(width);
                                ui.spacing_mut().item_spacing.y = 3.;
                                name(ui);
                                account(ui);
                            });
                        }
                    },
                );
            },
        );
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct FormHarness {
        state: Servers,
        rows: Vec<Server>,
        context: egui::Context,
        config: Config,
        root: std::path::PathBuf,
        time: f64,
        painted: Vec<(String, egui::Pos2)>,
        dashboard: bool,
        action: Option<ServerAction>,
    }
    impl FormHarness {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("eclipse-inline-servers-{}", uuid::Uuid::new_v4()));
            let config = Config {
                data_dir: root.join("data"),
                state_dir: root.join("state"),
                signaling_host: String::new(),
            };
            let (state, rows) = Servers::fixture();
            let context = egui::Context::default();
            crate::theme::apply(&context);
            context.style_mut(|style| style.animation_time = 0.);
            let mut harness = Self {
                state,
                rows,
                context,
                config,
                root,
                time: 0.,
                painted: Vec::new(),
                dashboard: false,
                action: None,
            };
            harness.frame(vec![]);
            harness.frame(vec![]);
            harness
        }
        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 0.2;
            let output = self.context.run(
                egui::RawInput {
                    time: Some(self.time),
                    focused: true,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000., 1000.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if self.dashboard {
                            use uu_core::{device_internet::EndpointStatus, host_runtime::{EndpointIdentity, EndpointSnapshot}};
                            let endpoints = self.rows.iter().map(|row| EndpointSnapshot {
                                identity: EndpointIdentity::Server { id: row.id.clone(), address: row.address.clone() },
                                name: row.name.clone(), status: EndpointStatus::Ready,
                            }).collect::<Vec<_>>();
                            self.state.assistance_dashboard(ui, Some(&self.config), &endpoints);
                        } else if let Some(action) = self.state.show(ui, Some(&self.config), &self.rows, true) {
                            self.action = Some(action);
                        }
                    });
                    self.state.dialogs(ctx, Some(&self.config));
                },
            );
            fn collect(shape: &egui::Shape, values: &mut Vec<(String, egui::Pos2)>) {
                match shape {
                    egui::Shape::Text(text) => values.push((
                        text.galley.job.text.clone(),
                        text.pos + text.galley.size() * 0.5,
                    )),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            collect(shape, values);
                        }
                    }
                    _ => {}
                }
            }
            self.painted.clear();
            for shape in output.shapes {
                collect(&shape.shape, &mut self.painted);
            }
        }
        fn click(&mut self, text: &str, index: usize) {
            let pos = self
                .painted
                .iter()
                .filter(|(label, _)| label == text)
                .nth(index)
                .unwrap_or_else(|| panic!("missing {text}: {:?}", self.painted))
                .1;
            self.press(pos);
        }
        fn icon(&mut self, name: &str, index: usize) {
            let id = egui::Id::new((name, &self.rows[index].id));
            let target = self.context.data(|d| d.get_temp::<egui::Rect>(id)).unwrap();
            self.press(target.center());
            self.frame(vec![]);
            self.frame(vec![]);
        }
        fn press(&mut self, pos: egui::Pos2) {
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![egui::Event::PointerMoved(pos), button(true)]);
            self.frame(vec![button(false)]);
        }
        fn replace_alias(&mut self, current: &str, replacement: &str) {
            let editor = self.painted.iter().filter(|(label, _)| label == current).count() - 1;
            self.click(current, editor);
            let key = |key, pressed, modifiers| egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers,
            };
            let command = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
            let mut events = vec![key(egui::Key::A, true, command), key(egui::Key::A, false, command)];
            if replacement.is_empty() {
                events.extend([
                    key(egui::Key::Backspace, true, Default::default()),
                    key(egui::Key::Backspace, false, Default::default()),
                ]);
            } else {
                events.push(egui::Event::Text(replacement.into()));
            }
            self.frame(events);
            self.frame(vec![]);
        }
        fn wait_saved(&mut self, generation: u64) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.state.labels.saved_generation() < generation || !self.state.labels.ready() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "inline alias save did not finish"
                );
                self.frame(vec![]);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            self.frame(vec![]);
        }
    }
    impl Drop for FormHarness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    fn texts(output: egui::FullOutput) -> Vec<String> {
        fn collect(shape: &egui::Shape, values: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => values.push(text.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, values);
                    }
                }
                _ => {}
            }
        }
        let mut values = Vec::new();
        for shape in output.shapes {
            collect(&shape.shape, &mut values);
        }
        values
    }
    #[test]
    fn each_server_contains_only_its_own_directory_and_never_exposes_routing_ids() {
        let (mut state, servers) = Servers::fixture();
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let render = |ctx: &egui::Context, state: &mut Servers| {
            egui::CentralPanel::default().show(ctx, |ui| {
                state.show(ui, None, &servers, true);
            });
        };
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000., 1000.),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input(), |ctx| render(ctx, &mut state));
        let labels = texts(ctx.run(input(), |ctx| render(ctx, &mut state)));
        let index = |value: &str| {
            labels
                .iter()
                .position(|label| label == value)
                .unwrap_or_else(|| panic!("missing {value}: {labels:?}"))
        };
        assert!(index("家里的服务器") < index("笔记本电脑"));
        assert!(index("笔记本电脑") < index("办公室电脑"));
        assert!(index("我的设备") < index("笔记本电脑") && index("工作设备") < index("办公室电脑"));
        assert!(!labels.iter().any(|label| label.contains("wss://") || label.contains("?account=")
            || matches!(label.as_str(), "本机共享已启用" | "本机共享已停用" | "服务器详情" | "分享屏幕")));
        assert_eq!(labels.iter().filter(|s| s.as_str() == "登录").count(), 2);
        assert_eq!(
            labels
                .iter()
                .filter(|label| *label == "在线设备（1）")
                .count(),
            2
        );
        assert!(!labels
            .iter()
            .any(|label| label.contains("route-id") || label.contains("本机（不应显示）")));
        assert_eq!(labels.iter().filter(|label| *label == "连接").count(), 2);
        assert!(state.directory.take_open().is_none());
    }
    #[test]
    fn server_addition_uses_only_account_enrollment() {
        let mut state = Servers::default();
        state.join.open();
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let _ = ctx.run(Default::default(), |ctx| state.dialogs(ctx, None));
        let labels = texts(ctx.run(Default::default(), |ctx| state.dialogs(ctx, None)));
        assert!(labels.iter().any(|label| label == "添加服务器"));
        assert!(!labels.iter().any(|label| label.contains("接入码")));
        assert!(labels.iter().any(|label| label == "账号密码"));
        assert!(labels.iter().any(|label| label == "记住登录凭据"));
        assert!(!labels.iter().any(|label| matches!(
            label.as_str(),
            "访问令牌" | "证书与高级设置" | "本机在服务器的设备名称"
        )));
    }
    #[test]
    fn account_login_and_claim_use_separate_credentials() {
        let mut h = FormHarness::new();
        h.state.join.open();
        h.frame(vec![]);
        h.frame(vec![]);
        assert!(h.painted.iter().any(|(s,_)|s=="账号密码"));
        assert!(h.painted.iter().any(|(s,_)|s=="记住登录凭据"));
        h.click("已获设备授权", 0);
        h.frame(vec![]);
        assert!(h.painted.iter().any(|(s,_)|s=="领取设备授权并加入网络"));
        assert!(h.painted.iter().any(|(s,_)|s=="复制 ID"));
        assert!(!h.painted.iter().any(|(s,_)|s=="账号密码"));
        assert!(!h.painted.iter().any(|(s,_)|s=="记住登录凭据"));
    }

    #[test]
    fn certificate_bypass_requires_local_opt_in_for_each_server() {
        let mut h = FormHarness::new();
        let visible = |h:&FormHarness,label:&str| h.painted.iter().any(|(s,_)|s == label);
        h.state.join.open();
        h.frame(vec![]);
        h.frame(vec![]);
        assert!(!visible(&h,super::super::CERTIFICATE_RISK));
        h.click(super::super::SKIP_CERTIFICATE,0);
        h.frame(vec![]);
        assert!(visible(&h,super::super::CERTIFICATE_RISK));

        assert!(!visible(&h,"服务器 CA 文件（自签名证书）"));
        h.click("已获设备授权",0);
        h.frame(vec![]);
        assert!(visible(&h,super::super::CERTIFICATE_RISK));
        h.replace_alias("wss://","wss://second.example.test");
        assert!(!visible(&h,super::super::CERTIFICATE_RISK));
        assert!(!visible(&h,"服务器 CA 文件（自签名证书）"));
    }

    #[test]
    fn member_sees_network_policy_and_admin_also_sees_account_creation() {
        use uu_core::internet::accounts::{Role,View};
        let mut network=super::super::account_network::Network::default();
        let mut view=View {email:"owner@example.test".into(),role:Role::Member,accounts:vec![],devices:vec![],zones:vec![],zone_rules:vec![],grants:vec![]};
        let ctx=egui::Context::default();
        let mut render = |view: &View, events: Vec<egui::Event>| ctx.run(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(1000.,950.))),
            events, ..Default::default()
        }, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| { network.show(ui,view); });
        });
        let mut tab = |view: &View, label: &str| {
            let output = render(view, vec![]);
            let pos = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(t.visual_bounding_rect().center()),
                _ => None,
            }).unwrap_or_else(|| panic!("missing tab {label}"));
            for pressed in [true, false] {
                render(view, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                }]);
            }
            texts(render(view, vec![]))
        };
        assert!(tab(&view, "区域与互联").iter().any(|s|s=="跨区域放行"));
        assert!(tab(&view, "设备例外").iter().any(|s|s=="设备例外规则"));
        let member = tab(&view, "账号");
        assert!(member.iter().any(|s|s=="修改密码"));
        assert!(!member.iter().any(|s|s=="新建账号"));
        view.role=Role::Admin;
        assert!(tab(&view, "账号").iter().any(|s|s=="新建账号"));
    }
    #[test]
    fn inline_alias_drafts_keep_unsaved_edits_across_refresh_and_confirm_only_a_successful_save() {
        let mut draft = AliasDraft {
            value: "unsaved draft".into(),
            baseline: "saved alias".into(),
            saving: Some((4, "unsaved draft".into())),
        };
        draft.sync("saved alias", 4, true);
        assert_eq!(draft.value, "unsaved draft");
        assert!(draft.dirty("saved alias") && draft.saving.is_none());
        draft.sync("alias changed in another window", 4, true);
        assert_eq!(draft.value, "unsaved draft");
        draft.saving = Some((4, "unsaved draft".into()));
        draft.sync("unsaved draft", 5, true);
        assert_eq!(draft.baseline, "unsaved draft");
        assert!(!draft.dirty("unsaved draft"));
        draft.value.clear();
        assert!(draft.dirty("unsaved draft"));
    }
    #[test]
    fn inline_save_requires_an_edit_and_clearing_an_alias_restores_the_default() {
        let mut harness = FormHarness::new();
        harness.icon("turn-edit", 0);
        harness.click("保存", 0);
        assert_eq!(harness.state.labels.saved_generation(), 0);
        assert!(!harness
            .config
            .at("connection-service-aliases.yaml")
            .exists());
        harness.replace_alias("家里的服务器", "新的别名");
        harness.click("保存", 0);
        harness.wait_saved(1);
        assert_eq!(
            harness.state.labels.alias(&harness.rows[0].address),
            "新的别名"
        );
        harness.icon("turn-edit", 0);
        harness.replace_alias("新的别名", "");
        harness.click("保存", 0);
        harness.wait_saved(2);
        assert!(harness
            .state
            .labels
            .alias(&harness.rows[0].address)
            .is_empty());
        assert!(harness
            .state
            .labels
            .display_name(&harness.rows[0].address)
            .starts_with("203.0.113.10:9443"));
    }
    #[test]
    fn server_editor_keeps_identity_private_and_confirms_before_removal() {
        let mut h = FormHarness::new();
        let has = |h: &FormHarness, label: &str| h.painted.iter().any(|(s, _)| s == label);
        h.icon("turn-edit", 1);
        for label in [
            "编辑服务器",
            "WSS 地址",
            "别名",
            "账号邮箱",
            "校验服务器证书",
            "删除服务器",
        ] {
            assert!(has(&h, label), "missing {label}");
        }
        assert!(has(&h, &public_server_address(&h.rows[1].address).unwrap()));
        assert!(!has(&h, &h.rows[1].address));
        h.click("删除服务器", 0);
        h.frame(Vec::new());
        assert!(has(&h, "确认删除") && h.action.is_none());
        h.click("取消", 0);
        h.frame(Vec::new());
        assert!(has(&h, "编辑服务器") && h.action.is_none());
        h.click("删除服务器", 0);
        h.frame(Vec::new());
        h.click("确认删除", 0);
        assert!(matches!(h.action.take(), Some(ServerAction::Remove { id }) if id == h.rows[1].id));
    }

    #[test]
    fn server_row_sign_in_and_enable_are_separate_operations() {
        let mut h = FormHarness::new();
        h.icon("turn-enable", 0);
        assert!(
            matches!(h.action.take(), Some(ServerAction::SetEnabled { id, enabled: false }) if id == h.rows[0].id)
        );
        h.click("登录", 0);
        h.frame(vec![]);
        h.frame(vec![]);
        for label in ["登录服务器", "账号邮箱", "账号密码", "登录并更新服务器"]
        {
            assert!(h.painted.iter().any(|(s, _)| s == label), "missing {label}");
        }
        assert!(h.action.is_none());
        assert!(!h.painted.iter().any(|(s, _)| s.contains("?account=")));
    }

    #[test]
    fn editor_changes_certificate_only_after_saving_and_rejects_changed_rows() {
        let mut h = FormHarness::new();
        h.icon("turn-edit", 0);
        h.click("校验服务器证书", 0);
        h.frame(vec![]);
        assert!(h.action.is_none());
        h.click("保存", 0);
        assert!(
            matches!(h.action.take(), Some(ServerAction::SetVerification { id, insecure_skip_verify: true }) if id == h.rows[0].id)
        );
        h.frame(vec![]);
        h.icon("turn-edit", 0);
        h.rows[0].name = "other@example.invalid".into();
        h.frame(vec![]);
        assert!(!h.state.editor_error.is_empty() && h.state.editor.is_none() && h.action.is_none());
    }
    #[test]
    fn share_is_a_separate_form_and_technical_settings_are_hidden_by_default() {
        let mut harness = FormHarness::new();
        let contains =
            |h: &FormHarness, text: &str| h.painted.iter().any(|(label, _)| label == text);
        assert!(!contains(&harness, "别名") && !contains(&harness, "管理账号网络"));
        assert!(!contains(&harness, "创建链接") && !contains(&harness, "码率"));
        assert!(!contains(&harness, "分享屏幕"));
        harness.dashboard = true;
        harness.frame(vec![]);
        harness.frame(vec![]);
        harness.click("分享屏幕", 0);
        harness.frame(Vec::new());
        assert!(harness.state.is_open());
        assert!(contains(&harness, "创建链接") && contains(&harness, "720p · 30 fps"));
        assert!(!contains(&harness, "码率"));
        harness.click("高级设置", 0);
        harness.frame(Vec::new());
        assert!(contains(&harness, "码率"));
        harness.click("关闭", 0);
        harness.frame(Vec::new());
        assert!(!harness.state.is_open());
        assert!(!contains(&harness, "创建链接"));
    }
}

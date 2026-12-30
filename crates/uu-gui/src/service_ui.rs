//! Windows GUI manages the one installed host. All host configuration and trust
//! mutations are service RPCs; dropping this frontend never stops the service.
use eframe::egui;
use crate::connection_service_ui::{endpoint, status};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use uu_core::service_admin::deployment::ServiceOrder;
use uu_core::{
    device_book::Sharing,
    device_trust::{Permissions, PublicDevice},
    host_admin,
    service_admin::{windows::*, PluginRequest, PluginSnapshot, Request, Response, TrustRequest, TrustSnapshot},
};
use windows_sys::Win32::System::Services::{SERVICE_RUNNING, SERVICE_STOPPED};
#[cfg(test)]
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
mod connections;
mod deployment;
mod worker;
use deployment::{automatic_restart_ready, Deployment, DeploymentOutcome};
#[cfg(test)]
use deployment::automatic_restart_safe;
use worker::{Event, Job};
pub(super) fn enrollment_restart_ready() -> anyhow::Result<bool> { deployment::automatic_restart_ready() }

use crate::connection_service_ui::Section;

#[derive(Default)]
pub(super) struct Entry {
    manager: Option<Manager>,
    requested_section: Option<Section>,
    requested_server_dialog: bool,
    deployment: Option<Deployment>,
    job: Option<mpsc::Receiver<deployment::Event>>,
    deployment_stage: deployment::Stage,
    feedback: super::ui_feedback::Feedback,
    loaded_plugins: Vec<uu_plugin_sdk::Manifest>,
    plugin_preferences: Option<uu_core::plugins::Preferences>,
    automatic_update_attempted: bool,
    automatic_plugin_attempts: std::collections::BTreeSet<String>,
    automatic_sync_enabled: bool,
    automatic_start_enabled: bool,
    automatic_start_checked: bool,
    automatic_job: bool,
    retry_after: Option<Instant>,
    deployment_error: String,
}
impl Entry {
    pub fn set_startup(&mut self,enabled:bool) {self.automatic_start_enabled=enabled;}
    pub fn take_open(&mut self) -> Option<crate::sessions::StreamTarget> { self.manager.as_mut().and_then(|manager| manager.pending_open.take()) }
    pub fn take_session_center(&mut self) -> bool {
        self.manager.as_mut().is_some_and(|manager|std::mem::take(&mut manager.session_center_requested))
    }
    pub fn take_chat_requested(&mut self) -> bool {
        self.manager.as_mut().is_some_and(|manager|std::mem::take(&mut manager.chat_requested))
    }
    pub fn host_chat_snapshot(
        &self,
        host: &super::sharing_ui::HostUi,
    ) -> (Vec<uu_core::chat::ChatMessage>, u64, Vec<uu_core::chat::ChatTarget>, Option<String>) {
        if host.running() {
            return host.chat_snapshot();
        }
        let Some(manager) = self.manager.as_ref().filter(|m| m.state == SERVICE_RUNNING && m.owns_profile()) else {
            return (Vec::new(), 0, Vec::new(), None);
        };
        (
            manager.chat_messages.clone(),
            manager.chat_latest_client_id,
            manager.chat_targets.clone(),
            manager.chat_error.clone(),
        )
    }
    pub fn send_host_chat(
        &mut self,
        host: &super::sharing_ui::HostUi,
        session: Option<String>,
        text: String,
    ) -> Result<(), String> {
        if host.running() {
            return host.send_chat(session, text);
        }
        let Some(manager) = self.manager.as_mut().filter(|m| m.state == SERVICE_RUNNING && m.owns_profile()) else {
            return Err(uu_i18n::text("后台服务未运行，无法发送消息").to_owned());
        };
        let clean = uu_core::chat::sanitize_message(&text).map_err(|e| e.to_string())?;
        manager.chat_error = None;
        manager.submit(Job::ChatSend { session, text: clean });
        Ok(())
    }
    pub fn clear_host_chat(&mut self, host: &super::sharing_ui::HostUi) {
        if host.running() {
            host.clear_chat();
            return;
        }
        if let Some(manager) = self.manager.as_mut().filter(|m| m.state == SERVICE_RUNNING && m.owns_profile()) {
            manager.chat_messages.clear();
            manager.chat_error = None;
            manager.submit(Job::ChatClear);
        }
    }
    pub fn session_summary(&self, host: &super::sharing_ui::HostUi) -> crate::host_sessions::Summary {
        if host.running() { return host.session_summary(); }
        self.manager.as_ref().filter(|m|m.state==SERVICE_RUNNING&&m.owns_profile())
            .and_then(|m|m.session_center.as_ref()).map(crate::host_sessions::Summary::from).unwrap_or_default()
    }
    pub fn open_servers(&mut self) {
        self.select_section(Section::Connections);
        self.requested_server_dialog = true;
    }
    pub fn session_center(&mut self, ui: &mut egui::Ui, host: &mut super::sharing_ui::HostUi) {
        if host.running() { host.session_center(ui); return; }
        let Some(manager) = &mut self.manager else {
            ui.weak(uu_i18n::text("正在读取主机服务…")); return;
        };
        if manager.state != SERVICE_RUNNING {
            ui.weak(uu_i18n::text("启动主机服务后，可在这里管理连接。")); return;
        }
        if !manager.owns_profile() {
            ui.weak(uu_i18n::text(if manager.has_other_profile() {
                "本机服务正在使用其它配置，请在对应的程序中管理会话。"
            } else { "后台服务未启动或尚未就绪" })); return;
        }
        manager.feedback.show(ui, manager.section.scope());
        manager.current_connections(ui);
    }
    pub fn assistance_notice(&self) -> Option<uu_core::device_auth::AssistanceNotice> {
        let manager = self.manager.as_ref()?;
        if manager.state != SERVICE_RUNNING || !manager.ready || !manager.owns_profile()
            || manager.assistance_review.is_some() { return None; }
        manager.assistance_notice.clone()
    }
    pub fn servers_dialog_open(&self) -> bool {
        self.requested_server_dialog || self.manager.as_ref().is_some_and(|manager| manager.service_connections.servers.is_open())
    }
    pub fn dialogs(&mut self, ctx: &egui::Context) -> bool {
        let Some(manager) = &mut self.manager else { return false; };
        manager.service_connections.servers.dialogs(ctx, manager.client_config.as_ref());
        manager.pairing_dialog(ctx, self.job.is_some())
    }
    pub fn set_loaded_plugins(&mut self,plugins:Vec<uu_plugin_sdk::Manifest>,preferences:Option<uu_core::plugins::Preferences>,automatic_sync:bool) {
        self.loaded_plugins=plugins;
        self.plugin_preferences=preferences;
        // A test/portable profile must not silently replace the machine-wide
        // host or publish its fresh plugin preferences to the existing host.
        self.automatic_sync_enabled=automatic_sync;
        if !automatic_sync && self.automatic_job && self.job.is_none() {
            self.deployment=None;
            self.automatic_job=false;
        }
    }
    pub fn poll(&mut self, ctx: &egui::Context, _host: &mut super::sharing_ui::HostUi) -> bool {
        if self.manager.is_none() {
            match Manager::new() {
                Ok(manager) => self.manager = Some(manager),
                Err(error) => self.feedback.error(super::ui_feedback::Scope::Services(0), error.to_string()),
            }
        }
        if let Some(manager) = &mut self.manager {
            manager.service_connections.poll(ctx, manager.client_config.as_ref());
            let _ = manager.service_connections.servers.take_changed();
            if std::mem::take(&mut self.requested_server_dialog) {
                manager.service_connections.servers.join_mut().open();
            }
            if let Some(target) = manager.service_connections.servers.take_open() { manager.pending_open = Some(target); }
            manager.loaded_plugins=self.loaded_plugins.clone();
            if let Some(section)=self.requested_section.take() {manager.section=section;}
            manager.poll();
            // File dialogs belong to the signed-in user, not the protected
            // host. Keep delivering selections while the panel is folded.
            if manager.owns_profile() && manager.state == SERVICE_RUNNING {
                if !manager.file_picker.busy() {
                    if let Some(picker) = manager.session_center.as_mut().and_then(|center| center.picker.take()) {
                        manager.file_picker.requested(picker, ctx);
                    }
                }
                if !manager.busy {
                    if let Some(request) = manager.file_picker.poll() {
                        manager.submit(Job::Rpc(Request::Admin { request }));
                    }
                }
            }
            if let Some(deployment)=manager.deployment.take() {self.deployment=Some(deployment);}
        }
        if !cfg!(test) && self.job.is_none() && self.deployment.is_none() {
            self.schedule_automatic_start();
            if self.automatic_sync_enabled && self.retry_after.is_none_or(|at|Instant::now()>=at) {
                self.schedule_automatic_sync();
            }
        }
        let mut installed = false;
        if let Some(job) = &self.job {
            let completed=loop { match job.try_recv() {
                Ok(deployment::Event::Stage(stage))=>self.deployment_stage=stage,
                Ok(deployment::Event::Done(result))=>break Some(result),
                Err(mpsc::TryRecvError::Empty)=>break None,
                Err(mpsc::TryRecvError::Disconnected)=>break Some(Err("Eclipse update worker exited without a completion result".into())),
            }
            };
            if let Some(result) = completed {
                self.job = None;
                match result {
                    Ok(DeploymentOutcome::Applied) => {
                        installed = true;
                        self.feedback.success(
                            super::ui_feedback::Scope::Services(0),
                            uu_i18n::text("服务程序操作已完成"),
                        );
                        if let Some(manager) = &mut self.manager {
                            manager.submit(Job::Refresh);
                        }
                    }
                    Ok(DeploymentOutcome::Cancelled) => self.feedback.report(
                        super::ui_feedback::Scope::Services(0),
                        super::ui_feedback::Kind::Info,
                        uu_i18n::text("已取消系统授权，服务尚未更新"),
                    ),
                    Ok(DeploymentOutcome::Deferred) => {
                        self.automatic_update_attempted=false;
                        self.automatic_plugin_attempts.clear();
                        self.retry_after=Some(Instant::now()+Duration::from_secs(5));
                        self.feedback.report(super::ui_feedback::Scope::Services(0),super::ui_feedback::Kind::Progress,
                            uu_i18n::text("更新正在等待串流结束或临时显示器关闭；未完成的显示器操作也需要先处理。"));
                    }
                    Ok(DeploymentOutcome::WaitingForInstallation) => {
                        // A legacy helper may not participate in the frontend
                        // owner. Keep observing it; never reprompt UAC in a loop.
                        self.feedback.report(super::ui_feedback::Scope::Services(0),super::ui_feedback::Kind::Info,
                            uu_i18n::text("另一个服务更新仍在进行；完成后会刷新状态，必要时请手动继续。"));
                        if let Some(manager)=&mut self.manager { manager.submit(Job::Refresh); }
                    }
                    Ok(DeploymentOutcome::Superseded) => {
                        self.feedback.report(super::ui_feedback::Scope::Services(0),super::ui_feedback::Kind::Info,
                            uu_i18n::text("已保留正在使用的服务版本；当前窗口不会自动替换较新或无法确认顺序的程序包。"));
                        if let Some(manager)=&mut self.manager { manager.submit(Job::Refresh); }
                    }
                    Err(error) => {
                        self.deployment_error=error;
                        self.feedback.error(super::ui_feedback::Scope::Services(0),uu_i18n::text("更新尚未完成，请重试或查看诊断详情。"));
                    }
                }
            }
        }
        if self.job.is_none() { if let Some(deployment) = self.deployment.take() {
            let automatic=std::mem::take(&mut self.automatic_job);
            if matches!(deployment,Deployment::Install) {self.automatic_update_attempted=true;}
            let (send, receive) = mpsc::channel();
            self.job = Some(receive);
            self.deployment_stage=deployment::Stage::Applying;
            self.feedback.clear_scope(&super::ui_feedback::Scope::Services(0));
            self.deployment_error.clear();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = deployment::execute(deployment, automatic, |stage| {
                    let _=send.send(deployment::Event::Stage(stage)); ctx.request_repaint();
                });
                let _ = send.send(deployment::Event::Done(result));
                ctx.request_repaint();
            });
        } }
        self.feedback.tick(ctx);
        ctx.request_repaint_after(Duration::from_millis(500));
        installed
    }
    pub fn keep_displays(&self) -> Option<bool> {
        self.manager.as_ref().filter(|m| m.owns_profile()).and_then(|m| m.keep_displays)
    }
    fn schedule_automatic_sync(&mut self) {
        self.schedule_automatic_sync_for(deployment::package());
    }
    fn schedule_automatic_start(&mut self) {
        if self.automatic_start_checked || !self.automatic_start_enabled {return;}
        let Some(manager)=&mut self.manager else {return;};
        if !manager.checked || manager.busy || manager.confirm.is_some() {return;}
        if !manager.owns_profile() || manager.update_needed() || !matches!(manager.state,SERVICE_STOPPED|SERVICE_RUNNING) {return;}
        // Once per launcher. A later manual stop must remain stopped.
        self.automatic_start_checked=true;
        if manager.state==SERVICE_STOPPED {
            manager.submit(Job::Start);
        }
    }
    fn schedule_automatic_sync_for(&mut self, package: Option<&uu_core::service_admin::deployment::Package>) {
        if !self.automatic_sync_enabled {return;}
        let Some(manager)=&self.manager else{return;};
        if !manager.owns_profile() { return; }
        if manager.busy || manager.confirm.is_some() || manager.dirty || manager.state==0 {return;}
        let idle=manager.state==SERVICE_STOPPED || manager.snapshot.as_ref().is_some_and(|s|s.connections.is_empty());
        if !idle {return;}
        if deployment::automatic_update_needed(manager.build.as_ref(), package) {
            if !self.automatic_update_attempted {
                self.automatic_update_attempted=true;
                self.automatic_job=true;
                self.deployment=Some(Deployment::Install);
            }
        } else if !manager.build.as_ref().zip(package)
            .is_some_and(|(build, package)| build.running_package(package)) {
            // The native plugin ABI is tied to the actual host build.
            return;
        } else if let (Some(snapshot),Some(preferences))=(&manager.plugins,&self.plugin_preferences) {
            let missing=manager.loaded_plugins.iter().filter(|loaded|!snapshot.plugins.iter().any(|p|p.id==loaded.id&&p.enabled&&p.compatible&&p.version==loaded.version)).collect::<Vec<_>>();
            let changed=snapshot.plugins.iter().find(|p| {
                (!preferences.get(&p.id).enabled&&p.preferences.enabled)
                    || (manager.loaded_plugins.iter().any(|loaded|loaded.id==p.id&&loaded.version==p.version)&&p.compatible&&p.preferences!=preferences.get(&p.id))
            });
            let key=format!("{}:{}:{:?}",missing.iter().map(|p|format!("{}:{}",p.id,p.library_sha256)).collect::<Vec<_>>().join("|"),serde_json::to_string(preferences).unwrap_or_default(),changed.map(|p|&p.id));
            if (!missing.is_empty()||changed.is_some())&&self.automatic_plugin_attempts.insert(key) {
                if let Some(plugin)=changed {
                    let request=PluginRequest::Save{id:plugin.id.clone(),expected:plugin.preferences.clone(),value:preferences.get(&plugin.id)};
                    self.manager.as_mut().unwrap().submit(Job::Rpc(Request::Plugins{request}));
                }else if !missing.is_empty() {
                    self.automatic_job=true;
                    self.deployment=Some(Deployment::ImportPlugins);
                }
            }
        }
    }
    pub fn open_pairing(&mut self) {
        self.select_section(Section::Pairing);
    }
    fn select_section(&mut self,section:Section) {
        self.requested_section=Some(section);
        if let Some(manager) = &mut self.manager {
            manager.section = section;
            self.requested_section=None;
        }
    }
    pub fn open_virtual_displays(&mut self, _ctx: &egui::Context) {
        self.select_section(Section::VirtualDisplays);
    }
    pub fn online(&self) -> bool {
        self.manager
            .as_ref()
            .is_some_and(|m| m.state == SERVICE_RUNNING && m.ready && m.owns_profile())
    }

    pub(crate) fn service_state(&self) -> status::State {
        use status::State;
        use windows_sys::Win32::System::Services::{SERVICE_START_PENDING, SERVICE_STOP_PENDING};
        if self.job.is_some() && self.deployment_stage == deployment::Stage::Applying {
            return State::Updating;
        }
        let Some(manager) = self.manager.as_ref().filter(|m| m.checked) else {
            return State::Checking;
        };
        match manager.state {
            0 => State::Missing,
            _ if manager.has_other_profile() => State::OtherProfile,
            SERVICE_START_PENDING => State::Starting,
            SERVICE_STOP_PENDING => State::Stopping,
            SERVICE_STOPPED => State::Stopped,
            SERVICE_RUNNING if manager.owns_profile() => State::running(
                self.online(),
                manager
                    .endpoint_status
                    .values
                    .as_deref()
                    .unwrap_or_default(),
            ),
            _ => State::NotReady,
        }
    }
    pub fn toggle(&mut self) {
        if self.job.is_some() || self.deployment.is_some() { return; }
        if let Some(manager) = &mut self.manager {
            if !manager.checked {
                return;
            }
            if manager.state == 0 {
                self.deployment = Some(Deployment::Install);
                return;
            }
            if !manager.owns_profile() {
                if manager.switch_ready() { manager.request_action(Confirmation::Update); }
                return;
            }
            if manager.state == SERVICE_RUNNING {
                manager.request_action(Confirmation::Stop);
            } else if manager.state == SERVICE_STOPPED {
                manager.submit(Job::Start);
            }
        }
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        host: &mut super::sharing_ui::HostUi,
        available: bool,
    ) -> bool {
        let installed = self.poll(ui.ctx(), host);
        if self.manager.is_none() {
            ui.weak(uu_i18n::text("后台服务管理未就绪"));
            self.feedback
                .show(ui, super::ui_feedback::Scope::Services(0));
            if !self.deployment_error.is_empty() {
                ui.collapsing(uu_i18n::text("诊断详情"),|ui|{ui.label(&self.deployment_error);});
            }
            return installed;
        }
        if let Some(manager) = &mut self.manager {
            if !manager.owns_profile() {
                self.show_status_card(ui, available);
                return installed;
            }
            manager.show_tabs(ui);
        }
        let section = self.manager.as_ref().map_or(Section::Management, |manager| manager.section);
        if section == Section::Management && !self.manager.as_ref().is_some_and(|manager|manager.connection_history.open) {
            self.show_status_card(ui, available);
        }
        if let Some(manager) = &mut self.manager {
            ui.add_enabled_ui(self.job.is_none(),|ui|manager.show_body(ui));
        }
        installed
    }

    fn show_status_card(&mut self, ui: &mut egui::Ui, available: bool) {
        let state = self.service_state();
        let Some(manager) = self.manager.as_mut() else {
            return;
        };
        let busy = self.job.is_some() || manager.busy || manager.confirm.is_some();
        let own = manager.owns_profile();
        let active = own && manager.state == SERVICE_RUNNING && manager.snapshot.is_some();
        let other = manager.has_other_profile();
        let package = deployment::package();
        let order = manager.build.as_ref().zip(package).map(|(build, package)| {
            package.automatic_order(build.installed.as_ref(), build.running.as_ref())
        });
        let outdated = order == Some(ServiceOrder::Newer);
        let summary = status::Summary::new(
            state,
            manager.endpoint_status.values.as_deref().filter(|_| active),
            manager
                .snapshot
                .as_ref()
                .filter(|_| active)
                .map(|s| s.connections.len()),
        )
        .service_label(manager.build.as_ref().and_then(service_card_label));
        section_frame(ui, |ui| {
            let header = summary.header(ui, |ui| {
                if manager.state == 0 {
                    if ui
                        .add_enabled(
                            available && !busy && manager.checked,
                            crate::theme::primary_button(uu_i18n::text("启用服务")),
                        )
                        .clicked()
                    {
                        self.deployment = Some(Deployment::Install);
                    }
                } else {
                    if own {
                        ui.add_enabled_ui(active && !busy, |ui| manager.firewall_menu(ui));
                        let stopped = manager.state == SERVICE_STOPPED;
                        if ui
                            .add_enabled(
                                !busy && matches!(manager.state, SERVICE_RUNNING | SERVICE_STOPPED),
                                crate::theme::secondary_button(uu_i18n::text(if stopped {
                                    "启动服务"
                                } else {
                                    "停止服务"
                                })),
                            )
                            .clicked()
                        {
                            if stopped {
                                manager.submit(Job::Start);
                            } else {
                                manager.request_action(Confirmation::Stop);
                            }
                        }
                    }
                    let label = uu_i18n::text(if other {
                        "切换到此配置"
                    } else if outdated {
                        "完成更新"
                    } else {
                        "重新部署服务"
                    });
                    if ui
                        .add_enabled(
                            !busy && (own || manager.switch_ready()),
                            crate::theme::secondary_button(label),
                        )
                        .clicked()
                    {
                        manager.request_action(Confirmation::Update);
                    }
                }
            });
            header.on_hover_ui(|ui| {
                ui.label(uu_i18n::text(
                    "开机自动运行；关闭此窗口后继续提供串流。配置和配对统一保存在服务中。",
                ));
                if let Some(build) = &manager.build {
                    version_labels(ui, build);
                }
            });
            if self.job.is_some() {
                ui.weak(uu_i18n::text(
                    if self.deployment_stage == deployment::Stage::Waiting {
                        "正在等待另一个服务更新完成…"
                    } else {
                        "正在完成更新…"
                    },
                ));
            }
            if other {
                ui.colored_label(
                    crate::theme::palette(ui.visuals()).warning,
                    uu_i18n::text(
                        "本机服务正在使用其它配置；切换后才会使用本目录的服务端设置和配对。",
                    ),
                );
                if !manager.switch_ready() {
                    ui.weak(uu_i18n::text("请先结束当前服务的串流，再切换配置。"));
                }
            }
            if own && manager.state != 0 && self.job.is_none() {
                let automatic = self.automatic_sync_enabled && !self.automatic_update_attempted;
                if let (Some(ServiceOrder::Newer), Some(build), Some(package)) = (order, &manager.build, package) {
                    if let Some(label) = version_transition(build, package) {
                        ui.small(label).on_hover_ui(|ui| version_labels(ui, build));
                    }
                }
                let message = match order {
                    Some(ServiceOrder::Newer) if automatic =>
                        Some("后台服务将在空闲时更新。Windows 可能请求管理员授权。"),
                    Some(ServiceOrder::Newer) =>
                        Some("随包后台较新，可点击“完成更新”手动部署。"),
                    Some(ServiceOrder::VerifyAccess) if automatic =>
                        Some("需要管理员授权核对后台版本。确认随包后台较新后才会更新。"),
                    Some(ServiceOrder::VerifyAccess | ServiceOrder::Unknown) =>
                        Some("无法确定后台版本的先后，已保留当前服务。如需切换，请手动重新部署。"),
                    _ => None,
                };
                if let Some(message) = message {
                    ui.colored_label(crate::theme::palette(ui.visuals()).warning, uu_i18n::text(message));
                }
            }
            if active {
                manager.status_entrances(ui, !busy && !manager.busy && manager.confirm.is_none());
            }
            self.feedback
                .show(ui, super::ui_feedback::Scope::Services(0));
            if !manager.connection_error.is_empty() && self.job.is_none() {
                ui.colored_label(
                    crate::theme::palette(ui.visuals()).danger,
                    &manager.connection_error,
                );
            }
        });
    }
}
fn section_card(ui: &mut egui::Ui, title: &str, contents: impl FnOnce(&mut egui::Ui)) {
    section_frame(ui, |ui| {
        crate::theme::section_title(ui, title);
        ui.add_space(8.);
        contents(ui);
    });
}
fn section_frame(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    let frame = crate::theme::card(ui.visuals());
    let width = (ui.available_width()
        - frame.inner_margin.sum().x
        - frame.outer_margin.sum().x
        - 2. * frame.stroke.width)
        .max(1.);
    frame.show(ui, |ui| {
        ui.set_width(width);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        contents(ui);
    });
    ui.add_space(12.);
}
fn service_card_label(build: &BuildStatus) -> Option<String> {
    if let Some(running) = &build.running {
        return Some(running.service_label());
    }
    let installed = build.installed.as_ref()?.service_label();
    Some(if build.process_id == 0 {
        installed
    } else {
        // A live PID whose image could not be read may still be on an older build.
        uu_i18n::format!("已安装 {installed}")
    })
}

fn version_transition(build: &BuildStatus, package: &uu_core::service_admin::deployment::Package) -> Option<String> {
    let current = build.running.as_ref().or(build.installed.as_ref())?.service_version.as_deref()?;
    let next = package.service_version.as_deref()?;
    (current != next).then(|| uu_i18n::format!("后台服务 v{current} → v{next}"))
}

fn version_labels(ui: &mut egui::Ui, build: &BuildStatus) {
    if let Some(running) = &build.running {
        ui.label(uu_i18n::format!(
            "后台运行版本：{} · PID {}",
            running.service_detail(),
            build.process_id
        ))
        .on_hover_text(&running.revision);
    } else if build.process_id != 0 {
        ui.label(uu_i18n::text("运行版本暂不可读"));
    }
    if let Some(installed) = &build.installed {
        ui.label(uu_i18n::format!("后台安装版本：{}", installed.service_detail()))
            .on_hover_text(&installed.revision);
    }
    ui.weak(crate::build_info::label()).on_hover_text(env!("UU_BUILD_COMMIT"));
}
#[derive(Clone)]
enum Confirmation {
    Update,
    ImportPlugins,
    Stop,
    Restart,
}
struct Manager {
    client_config: Option<uu_core::Config>,
    pending_open: Option<crate::sessions::StreamTarget>,
    community_contact: Option<String>,
    expected_profile: Option<String>,
    allow_legacy_profile: bool,
    virtual_display: super::virtual_display_ui::State,
    worker: worker::Worker,
    state: u32,
    build: Option<BuildStatus>,
    ready: bool,
    checked: bool,
    connection_error: String,
    keep_displays: Option<bool>,
    snapshot: Option<host_admin::Snapshot>,
    session_controls: Vec<host_admin::SessionControl>,
    session_center: Option<host_admin::SessionCenter>,
    session_center_requested: bool,
    chat_requested: bool,
    chat_messages: Vec<uu_core::chat::ChatMessage>,
    chat_latest_client_id: u64,
    chat_targets: Vec<uu_core::chat::ChatTarget>,
    chat_error: Option<String>,
    file_picker: crate::host_sessions::FilePushPicker,
    session_controls_error: String,
    connection_history: super::connection_history_ui::State,
    trust: Option<TrustSnapshot>,
    plugins:Option<PluginSnapshot>,
    service_connections: connections::State,
    tailnet: crate::connection_service_ui::tailscale::Panel,
    endpoints: Vec<(String, String)>,
    endpoint_status: crate::connection_service_ui::endpoint::Cache,
    pending: Vec<uu_core::service_admin::Pairing>,
    assistance_review: Option<uu_core::device_auth::AssistanceReview>,
    assistance_notice: Option<uu_core::device_auth::AssistanceNotice>,
    draft: Sharing,
    revision: String,
    dirty: bool,
    busy: bool,
    section: Section,
    feedback: super::ui_feedback::Feedback,
    job_section: Option<Section>,
    pairing_draft: Option<PairingDraft>,
    pairing: ServicePairing,
    confirm: Option<Confirmation>,
    deployment: Option<Deployment>,
    loaded_plugins: Vec<uu_plugin_sdk::Manifest>,
}

struct PairingDraft {
    id: String,
    code: crate::pairing_ui::IncomingCode,
    permissions: Permissions,
}

impl Manager {
    fn new() -> anyhow::Result<Self> {
        let config = uu_core::Config::from_env()?;
        let expected_profile = uu_core::service_profile::directory_key(&config.data_dir)?;
        let allow_legacy_profile = false;
        let mut manager = Self::with_worker(worker::Worker::start());
        manager.expected_profile = Some(expected_profile);
        manager.client_config = Some(config);
        manager.allow_legacy_profile = allow_legacy_profile;
        Ok(manager)
    }
    #[cfg(test)]
    fn empty(sender: mpsc::SyncSender<Job>, events: mpsc::Receiver<Event>, stop: Arc<AtomicBool>) -> Self {
        Self::with_worker(worker::Worker::from_channels(sender, events, stop))
    }
    fn with_worker(worker: worker::Worker) -> Self {
        Self {
            client_config: None, pending_open: None, community_contact: None,
            expected_profile: None,
            allow_legacy_profile: true,
            virtual_display: Default::default(),
            worker,
            state: 0,
            build: None,
            ready: false,
            checked: false,
            connection_error: String::new(),
            keep_displays: None,
            snapshot: None,
            session_controls: Vec::new(),
            session_center: None,
            session_center_requested: false,
            chat_requested: false,
            chat_messages: Vec::new(),
            chat_latest_client_id: 0,
            chat_targets: Vec::new(),
            chat_error: None,
            file_picker: Default::default(),
            session_controls_error: String::new(),
            connection_history: Default::default(),
            trust: None,
            plugins:None,
            service_connections: Default::default(),
            tailnet: Default::default(),
            endpoints: vec![],
            endpoint_status: Default::default(),
            pending: vec![],
            assistance_review: None,
            assistance_notice: None,
            draft: Sharing::default(),
            revision: String::new(),
            dirty: false,
            busy: false,
            section: Section::Management,
            feedback: Default::default(),
            job_section: None,
            pairing_draft: None,
            pairing: Default::default(),
            confirm: None,
            deployment: None,
            loaded_plugins: Vec::new(),
        }
    }
    fn submit(&mut self, job: Job) {
        let foreground = job.foreground();
        if foreground && self.busy {
            return;
        }
        match self.worker.sender.try_send(job) {
            Ok(()) => {
                if foreground {
                    self.busy = true;
                    self.job_section = Some(self.section);
                }
            }
            Err(error) => self.feedback.error(
                self.section.scope(),
                error.to_string(),
            ),
        }
    }
    fn completion_scope(&mut self) -> super::ui_feedback::Scope {
        self.job_section.take().unwrap_or(self.section).scope()
    }
    fn report_completion(&mut self, result: Result<String, String>) {
        let scope = self.completion_scope();
        match result {
            Ok(text) => self.feedback.success(scope, text),
            Err(text) => self.feedback.error(scope, text),
        }
    }
    fn report_info(&mut self, text: impl Into<String>) {
        let scope = self.completion_scope();
        self.feedback
            .report(scope, super::ui_feedback::Kind::Info, text);
    }
    fn poll(&mut self) {
        loop {
            let event = match self.worker.events.try_recv() {
                Ok(event) => event,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.ready = false;
                    self.keep_displays = None;
                    self.snapshot = None;
                    self.busy = false;
                    self.endpoint_status.retire();
                    self.endpoints.clear();
                    self.connection_error = uu_i18n::text("后台管理工作线程已结束").into();
                    break;
                }
            };
            match event {
                Event::Endpoints {owner, result} => {
                    self.endpoint_status.update(owner, match result {
                        Ok(Response::Endpoints { endpoints }) => Ok(endpoints),
                        Ok(Response::Error { message }) | Err(message) => Err(message),
                        _ => Err("unexpected endpoint status response".into()),
                    });
                }
                Event::History(result) => self.connection_history.update(match result {
                    Ok(Response::ConnectionHistory { snapshot }) => Ok(snapshot),
                    Ok(Response::Error { message }) | Err(message) => Err(message),
                    _ => Err(uu_i18n::text("请更新并重启主机服务以读取连接历史。").into()),
                }),
                Event::SessionControls(result) => match result {
                    Ok(Response::Admin { response: host_admin::Response::SessionCenter { center } }) => {
                        self.session_controls = center.sessions.clone();
                        self.session_center = Some(center);
                        self.session_controls_error.clear();
                    }
                    Ok(Response::Admin { response: host_admin::Response::SessionControls { sessions } }) => {
                        self.session_center = None;
                        self.session_controls = sessions;
                        self.session_controls_error.clear();
                    }
                    Ok(Response::Admin { response: host_admin::Response::Error { message } })
                    | Ok(Response::Error { message })
                    | Err(message) => {
                        self.session_controls.clear();
                        self.session_center = None;
                        self.session_controls_error = message;
                    }
                    _ => {
                        self.session_controls.clear();
                        self.session_center = None;
                        self.session_controls_error = uu_i18n::text("请更新并重启后台服务以读取逐会话控制。").into();
                    }
                },
                Event::Chat(result) => match result {
                    Ok(Response::Admin {
                        response:
                            host_admin::Response::ChatMessages {
                                messages,
                                latest_id: _,
                                latest_client_id,
                                targets,
                            },
                    }) => {
                        for msg in messages {
                            if !self.chat_messages.iter().any(|m| m.id == msg.id) {
                                self.chat_messages.push(msg);
                                if self.chat_messages.len() > uu_core::chat::MAX_HISTORY {
                                    self.chat_messages.remove(0);
                                }
                            }
                        }
                        self.chat_latest_client_id = self.chat_latest_client_id.max(latest_client_id);
                        self.chat_targets = targets;
                    }
                    Ok(Response::Admin {
                        response: host_admin::Response::ChatSent { message },
                    }) => {
                        if !self.chat_messages.iter().any(|m| m.id == message.id) {
                            self.chat_messages.push(message);
                            if self.chat_messages.len() > uu_core::chat::MAX_HISTORY {
                                self.chat_messages.remove(0);
                            }
                        }
                        self.chat_error = None;
                    }
                    Ok(Response::Admin {
                        response: host_admin::Response::Applied,
                    }) => {
                        self.chat_messages.clear();
                        self.chat_error = None;
                    }
                    Ok(Response::Admin {
                        response: host_admin::Response::Error { message },
                    })
                    | Ok(Response::Error { message })
                    | Err(message) => {
                        self.chat_error = Some(message);
                    }
                    _ => {}
                },
                Event::State {
                    state,
                    build,
                    response,
                } => {
                    let current_owner=build.as_ref().map(|build|(build.process_id,build.profile.clone()));
                    self.endpoint_status.observe(current_owner,state==SERVICE_RUNNING);
                    self.state = state;
                    self.build = build;
                    self.checked = true;
                    let response = response.map(|response| match response {
                        Response::ProfileStatus { profile, response } => {
                            if let Some(build) = &mut self.build { build.profile=Some(profile.id); }
                            *response
                        },
                        response => response,
                    });
                    self.assistance_review = None;
                    self.assistance_notice = None;
                    match response {
                        Ok(Response::Status {
                            ready,
                            keep_virtual_displays,
                            endpoints,
                            pending,
                            assistance_review,
                            assistance_notice,
                            snapshot,
                        }) => {
                            self.connection_error.clear();
                            self.keep_displays = keep_virtual_displays;
                            self.ready = ready;
                            self.endpoints = endpoints;
                            self.pending = pending;
                            self.assistance_review = assistance_review;
                            self.assistance_notice = assistance_notice;
                            self.session_controls.retain(|session| snapshot.connections.iter().any(|connection| connection.id == session.id));
                            if snapshot.connections.is_empty() { self.session_controls_error.clear(); }
                            if !self.dirty {
                                if let Some(server) = &snapshot.server {
                                    self.draft = server.saved.clone();
                                    self.revision = server.revision.clone();
                                }
                            }
                            self.snapshot = Some(snapshot);
                        }
                        Ok(Response::Error { message }) | Err(message) => {
                            self.ready = false;
                            self.keep_displays = None;
                            self.snapshot = None;
                            self.session_controls.clear();
                        self.session_center = None;
                            self.session_controls_error.clear();
                            self.service_connections.snapshot = None;
                            self.pending.clear();
                            self.endpoints.clear();
                            self.endpoint_status.retire();
                            self.connection_error = message;
                        }
                        _ => {
                            self.ready = false;
                            self.snapshot = None;
                            self.endpoint_status.retire();
                        }
                    }
                }
                Event::Connections { completed, result } => {
                    if completed {
                        self.busy = false;
                    }
                    if let Some(notice) = self.service_connections.apply(completed, result) {
                        if completed {
                            self.report_completion(notice);
                        }
                    }
                }
                Event::Plugins { completed, result } => {
                    if completed {self.busy=false;}
                    match result {
                        Ok(Response::Plugins{snapshot})=>{
                            self.apply_plugin_snapshot(snapshot);
                            if completed {self.report_completion(Ok(uu_i18n::text("后台插件设置已保存，服务已重启").into()));}
                        }
                        Ok(Response::Error{message})|Err(message)=>if completed{self.report_completion(Err(message));},
                        _=>{},
                    }
                }
                Event::Done(result) => {
                    self.busy = false;
                    match result {
                        Ok(Response::Error { message }) | Err(message) => self.report_completion(Err(message)),
                        Ok(Response::Admin {
                            response: host_admin::Response::Error { message },
                        }) => self.report_completion(Err(message)),
                        Ok(Response::CommunityContact { code }) => {
                            self.community_contact = Some(code);
                            self.report_completion(Ok(uu_i18n::text("设备码已复制。请在另一台设备粘贴，配对窗口开放 5 分钟。").into()));
                        }
                        Ok(Response::AccountReconnectQueued) => self.report_completion(Ok(
                            crate::connection_service_ui::endpoint::reconnect_queued().into(),
                        )),
                        Ok(Response::Admin { response: host_admin::Response::FilesQueued { selected } }) => {
                            self.report_completion(Ok(uu_i18n::format!("已请求向控制端发送 {selected} 个所选项目。")));
                        }
                        Ok(Response::Admin {
                            response: host_admin::Response::Saved { .. },
                        }) => {
                            self.dirty = false;
                            self.report_completion(Ok(uu_i18n::text(
                                "已保存到服务。媒体默认值用于新连接；显示器上限立即生效。",
                            ).into()));
                        }
                        Ok(Response::Firewall { message }) => self.report_info(message),
                        _ => self.report_completion(Ok(uu_i18n::text("操作已完成").into())),
                    }
                }
                Event::Trust { completed, result } => {
                    if completed {
                        self.busy = false;
                    }
                    match result {
                        Ok(Response::Trust { snapshot }) => {
                            self.trust = Some(snapshot);
                            if completed {
                                if self.pairing.password_submitted {
                                    self.pairing.password.clear();
                                }
                                self.pairing.password_submitted = false;
                                self.report_completion(Ok(uu_i18n::text("操作已完成").into()));
                            }
                        }
                        Ok(Response::Error { message }) | Err(message) => {
                            if completed {
                                self.pairing.password_submitted = false;
                                self.report_completion(Err(message));
                            }
                        }
                        _ => {}
                    }
                    // Periodic trust inspection is not a completion for another job.
                }
            }
        }
    }
    fn configuration_actions(&mut self, ui:&mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.dirty,
                    crate::theme::primary_button(uu_i18n::text("保存设置")),
                )
                .clicked()
            {
                self.save(false);
            }
            if ui
                .add_enabled(
                    self.dirty,
                    crate::theme::secondary_button(uu_i18n::text("还原修改")),
                )
                .clicked()
            {
                self.dirty = false;
                if let Some(server) =
                    self.snapshot.as_ref().and_then(|s| s.server.as_ref())
                {
                    self.draft = server.saved.clone();
                    self.revision = server.revision.clone();
                }
            }
            if ui
                .add(crate::theme::secondary_button(uu_i18n::text(
                    "保存并重启服务",
                )))
                .clicked()
            {
                self.request_action(Confirmation::Restart);
            }
        });
    }
    fn save(&mut self, restart: bool) {
        if self.snapshot.is_none() || self.busy {
            return;
        }
        let save=host_admin::Request::Save{revision:self.revision.clone(),settings:self.draft.clone(),restart};
        let mesh_changed=self.snapshot.as_ref().and_then(|s|s.server.as_ref()).is_some_and(|server|
            self.draft.community_mesh_enabled != server.saved.community_mesh_enabled || self.draft.community_mesh != server.saved.community_mesh);
        if self.draft.mesh_enabled() && (restart || (self.section==Section::Connections && mesh_changed)) {
            let Some(config)=self.client_config.clone() else {
                self.feedback.error(self.section.scope(),uu_i18n::text("当前配置不可用"));
                return;
            };
            self.submit(Job::SaveWithBootstrap{config,save});
        } else {
            self.submit(Job::Rpc(Request::Admin{request:save}));
        }
    }
    fn request_action(&mut self, action:Confirmation) {
        if self.busy || self.confirm.is_some() || self.deployment.is_some() {return;}
        if self.state==SERVICE_STOPPED || self.snapshot.as_ref().is_some_and(|s|s.connections.is_empty()) {
            self.apply_action(action);
        } else {
            self.confirm=Some(action);
        }
    }
    fn update_needed(&self) -> bool {
        !self.owns_profile() || deployment::automatic_update_needed(self.build.as_ref(), deployment::package())
    }
    fn owns_profile(&self) -> bool {
        let Some(expected) = &self.expected_profile else { return true; };
        match self.build.as_ref().and_then(|build|build.profile.as_ref()) {
            Some(active) => active == expected,
            None => self.allow_legacy_profile,
        }
    }
    fn has_other_profile(&self) -> bool {
        self.state != 0 && self.expected_profile.as_ref().zip(
            self.build.as_ref().and_then(|build|build.profile.as_ref())
        ).is_some_and(|(expected, active)| expected != active)
    }
    fn switch_ready(&self) -> bool {
        self.state == SERVICE_STOPPED || self.snapshot.as_ref().is_some_and(|s|s.connections.is_empty())
    }
    fn apply_action(&mut self, action:Confirmation) {
        match action {
            Confirmation::Update=>self.deployment=Some(Deployment::Install),
            Confirmation::ImportPlugins=>self.deployment=Some(Deployment::ImportPlugins),
            Confirmation::Stop=>self.submit(Job::Stop),
            Confirmation::Restart=>self.save(true),

        }
    }
    fn show_confirmation(&mut self,ctx:&egui::Context) {
        if self.confirm.is_none(){return;}
        if self.state==SERVICE_STOPPED || self.snapshot.as_ref().is_some_and(|s|s.connections.is_empty()) {
            if let Some(action)=self.confirm.take(){self.apply_action(action);}
            return;
        }
        let id = egui::Id::new("service-action-confirmation");
        if crate::ui::back::take(ctx, Some(id)) {
            self.confirm = None;
            return;
        }
        let mut accept=false;let mut cancel=false;
        egui::Window::new(uu_i18n::text("确认继续"))
            .id(id)
            .anchor(egui::Align2::CENTER_CENTER,egui::Vec2::ZERO)
            .collapsible(false).resizable(false).default_width(420.).show(ctx,|ui|{
                if let Some(snapshot)=&self.snapshot {
                    ui.label(uu_i18n::format!("此操作会断开当前 {} 个串流会话。",snapshot.connections.len()));
                }else{ui.label(uu_i18n::text("无法确认当前连接数；此操作可能会断开正在进行的串流。"));}
                ui.horizontal(|ui|{
                    accept=ui.add(crate::theme::primary_button(uu_i18n::text("确认继续"))).clicked();
                    cancel=ui.add(crate::theme::secondary_button(uu_i18n::text("取消"))).clicked();
                });
            });
        if accept {if let Some(action)=self.confirm.take(){self.apply_action(action);}}
        else if cancel {self.confirm=None;}
    }
    fn apply_plugin_snapshot(&mut self,snapshot:PluginSnapshot) {
        self.plugins=Some(snapshot);
    }
    fn plugins_ui(&mut self,ui:&mut egui::Ui,enabled:bool) {
        // The user's loaded extensions define the product surface. Stale
        // protected files, disabled extensions and SDK failures do not add UI.
        let providers=uu_core::plugins::registry().descriptors();
        for loaded in self.loaded_plugins.clone() {
            let installed=self.plugins.as_ref().and_then(|s|s.plugins.iter().find(|p|p.id==loaded.id)).cloned();
            let ready=installed.as_ref().is_some_and(|p|p.enabled&&p.compatible&&p.error.is_empty()&&p.version==loaded.version);
            ui.push_id(("connection-plugin",&loaded.id),|ui| {
                section_card(ui,&loaded.name,|ui| {
                    if ready {
                        ui.weak(uu_i18n::text("已就绪"));
                    }else{
                        ui.weak(uu_i18n::text(if uu_core::Config::from_env().ok().is_some_and(|c|c.profile_dir().is_some()) {
                            "此便携配置尚未同步到本机服务，可手动完成配置。"
                        }else {"正在完成插件配置；串流空闲后会自动应用。"}));
                        if ui.add_enabled(enabled,crate::theme::secondary_button(uu_i18n::text("完成配置"))).clicked() {
                            self.request_action(if self.update_needed(){Confirmation::Update}else{Confirmation::ImportPlugins});
                        }
                    }
                    if let Some(provider)=providers.iter().find(|p|p.id==loaded.id) {
                        let mut selected=self.draft.plugin_services.iter().any(|id|id==provider.id);
                        if ui.add_enabled_ui(enabled,|ui|crate::theme::switch(ui,&mut selected,provider.name)).inner.changed() {
                            self.draft.plugin_services.retain(|id|id!=provider.id);
                            if selected {self.draft.plugin_services.push(provider.id.into());}
                            self.dirty=true;
                        }
                    }
                    ui.collapsing(uu_i18n::text("诊断详情"),|ui| {
                        ui.label(format!("{} · v{}",loaded.id,loaded.version));
                        if let Some(snapshot)=&self.plugins {ui.small(&snapshot.directory);}
                        if let Some(plugin)=&installed {
                            if !plugin.error.is_empty(){ui.label(&plugin.error);}
                            ui.monospace(serde_json::to_string_pretty(&plugin.preferences).unwrap_or_default());
                        }
                    });
                });
            });
        }
    }
    fn status_entrances(&mut self, ui: &mut egui::Ui, enabled: bool) {
        match self.endpoint_status.values.as_deref() {
            Some(entries) if !entries.is_empty() => {
                if let Some(identity) = status::entrances(
                    ui,
                    entries,
                    self.service_connections.servers.labels().names(),
                    enabled,
                ) {
                    self.submit(Job::Rpc(Request::ReconnectAccount { identity }));
                }
            }
            None if !self.endpoints.is_empty() => {
                ui.horizontal_wrapped(|ui| {
                    for (name, _) in &self.endpoints {
                        endpoint::unknown(ui, name);
                    }
                });
                if !self.endpoint_status.error.is_empty() {
                    ui.collapsing(uu_i18n::text("诊断详情"), |ui| {
                        ui.label(&self.endpoint_status.error);
                    });
                }
            }
            _ => {
                ui.weak(uu_i18n::text("当前没有可用的连接入口。"));
            }
        }
    }

    fn firewall_menu(&mut self, ui: &mut egui::Ui) {
        use uu_plugin_sdk::ui::{icon_menu, Icon};
        icon_menu(ui, Icon::More, uu_i18n::text("防火墙工具"), |ui| {
            crate::theme::compact_menu_style(ui);
            ui.set_width(158.);
            let check = crate::theme::menu_action(ui, true, uu_i18n::text("检查防火墙")).clicked();
            let repair = crate::theme::menu_action(ui, true, uu_i18n::text("修复防火墙"))
                .on_hover_text(uu_i18n::text("为当前程序补齐 IPv4 和 IPv6 入站规则，仅开放专用/域网络的服务、发现及串流端口。已有阻止规则和公用网络设置保持不变。"))
                .clicked();
            if check || repair {
                self.submit(Job::Rpc(Request::Firewall { repair }));
                ui.close_menu();
            }
        });
    }

    fn show_tabs(&mut self, ui: &mut egui::Ui) {
        self.virtual_display.poll(None);
        ui.add_space(10.);
        ui.add_enabled_ui(self.confirm.is_none(), |ui| {
            self.section.navigation(ui);
        });
        ui.add_space(10.);
    }
    fn show_body(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(self.confirm.is_none(),|ui|self.show_body_contents(ui));
        self.show_confirmation(ui.ctx());
    }
    fn show_body_contents(&mut self, ui: &mut egui::Ui) {
        if let Some(code) = self.community_contact.take() { ui.ctx().copy_text(code); }
        self.feedback.tick(ui.ctx());
        self.feedback
            .show(ui, self.section.scope());
        let enabled = self.snapshot.is_some() && !self.busy;
        match self.section {
            Section::Management => {
                if self.connection_history.open {
                    let source=self.expected_profile.as_ref().filter(|_| self.state==SERVICE_RUNNING && self.owns_profile())
                        .map(|p| crate::connection_history_ui::ReportSource::Service(p.clone()));
                    if self.connection_history.show(ui,source) {self.submit(Job::HistoryRefresh);}
                    return;
                }
                self.service_connections.servers.assistance_dashboard(
                    ui, self.client_config.as_ref(), self.endpoint_status.values.as_deref().unwrap_or_default(),
                );
                section_card(ui, uu_i18n::text("会话"), |ui| self.connections(ui));
            }
            Section::Input | Section::AudioVideo | Section::Encoder | Section::Pairing => {
                let title = match self.section {
                    Section::Input => uu_i18n::text("输入"),
                    Section::AudioVideo => uu_i18n::text("音频 / 视频"),
                    Section::Encoder => uu_i18n::text("编码器"),
                    _ => uu_i18n::text("配对设置"),
                };
                section_card(ui, title, |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        let before = self.draft.clone();
                        match self.section {
                            Section::Input | Section::AudioVideo | Section::Encoder => {
                                let monitors = self
                                    .snapshot
                                    .as_ref()
                                    .and_then(|s| s.server.as_ref())
                                    .map(|s| s.monitors.clone())
                                    .unwrap_or_default();
                                super::server_config_ui::edit(
                                    ui,
                                    &mut self.draft,
                                    match self.section {
                                        Section::Input => 2,
                                        Section::AudioVideo => 0,
                                        _ => 1,
                                    },
                                    &monitors,
                                    false,
                                    false,
                                    false,
                                );
                            }
                            Section::Pairing => {
                                super::server_config_ui::device_name(ui, &mut self.draft, true);
                                if let Some(snapshot) = &self.trust {
                                    let mut commands = vec![];
                                    self.pairing.show(ui, snapshot, &mut commands);
                                    if let Some(request) = commands.pop() {
                                        self.submit(Job::Rpc(Request::Trust { request }));
                                    }
                                }
                            }
                            _ => unreachable!(),
                        }
                        self.dirty |= self.draft != before;
                        self.configuration_actions(ui);
                    });
                });
            }
            Section::Connections => {
                section_frame(ui, |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        let before=self.draft.clone();
                        crate::connection_service_ui::ip_settings(
                            ui,
                            &mut self.draft.ip_enabled,
                            &mut self.draft.ipv6_enabled,
                            &mut self.draft.service_port,
                            &mut self.draft.discovery_port,
                            &mut self.draft.stream_udp_ports,
                        );
                        self.dirty |= self.draft!=before;
                    });
                });
                section_frame(ui, |ui| {
                    let old = self.draft.tailscale_enabled;
                    let quick_apply = ui
                        .add_enabled_ui(enabled, |ui| {
                            self.tailnet.host(
                                ui,
                                self.client_config.as_ref(),
                                true,
                                &mut self.draft.tailscale_enabled,
                            )
                        })
                        .inner;
                    self.dirty |= self.draft.tailscale_enabled != old;
                    if quick_apply && enabled {
                        self.request_action(Confirmation::Restart);
                    }
                });
                if let Some(request)=self.service_connections.show(ui,enabled,self.client_config.as_ref()) {
                    self.submit(Job::Rpc(Request::Connections{request}));
                }
                ui.add_space(12.);
                section_card(ui, uu_i18n::text("社区网络"), |ui| {
                    use crate::connection_service_ui::community;
                    use uu_core::host_runtime::EndpointIdentity;
                    ui.weak(uu_i18n::text("社区节点只帮助设备直连。入口离线时会寻找已知的其他节点，不中转串流。"));
                    let before = (self.draft.community_mesh_enabled, self.draft.community_mesh.clone());
                    let endpoints = self.endpoint_status.values.as_deref().unwrap_or(&[]);
                    let action = |ui: &mut egui::Ui, identity: EndpointIdentity| {
                        let endpoint = endpoints.iter().find(|endpoint| endpoint.identity == identity);
                        if let Some(endpoint) = endpoint {
                            crate::connection_service_ui::endpoint::show(ui, endpoint, self.service_connections.servers.labels().names());
                        }
                        let ready = endpoint.is_some_and(|endpoint| matches!(endpoint.status, uu_core::device_internet::EndpointStatus::Ready));
                        ui.add_enabled(enabled && ready, crate::theme::secondary_button(
                            uu_i18n::text("复制设备码并允许配对"))).clicked()
                    };
                    community::mesh_settings(ui,self.client_config.as_ref(),&mut self.draft.community_mesh,&mut self.draft.community_mesh_enabled,enabled);
                    let mesh = action(ui, EndpointIdentity::CommunityMesh);
                    self.dirty |= before != (self.draft.community_mesh_enabled, self.draft.community_mesh.clone());
                    if mesh { self.submit(Job::Rpc(Request::CommunityMeshContact)); }
                });
                self.plugins_ui(ui,enabled);
                ui.add_enabled_ui(enabled,|ui| {
                    self.configuration_actions(ui);
                    if self.dirty || self.snapshot.as_ref().and_then(|s|s.server.as_ref()).is_some_and(|s|s.saved!=s.active) {
                        ui.weak(uu_i18n::text("名称、端口和连接入口变更需要重启服务；重启会断开当前串流。"));
                    }
                });
            }
            Section::VirtualDisplays => {
                section_frame(ui, |ui| {
                    if self.snapshot.is_some() {
                        let service_busy = self.busy;
                        ui.add_enabled_ui(!service_busy, |ui| {
                            self.virtual_display.show_background_inline(ui);
                        });
                    } else {
                        ui.strong(uu_i18n::text("虚拟显示器"));
                        ui.weak(uu_i18n::text("启动服务后可在这里管理虚拟显示器。"));
                    }
                });
            }
        }
    }
    fn pairing_dialog(&mut self, ctx: &egui::Context, deploying: bool) -> bool {
        if self.state != SERVICE_RUNNING || !self.ready || !self.owns_profile() {
            self.pairing_draft = None;
            return false;
        }
        if let Some(review) = self.assistance_review.as_ref() {
            let (announce, decision) = crate::pairing_ui::review_assistance(ctx, review, !self.busy && !deploying);
            if let Some(allow) = decision {
                let id = review.id;
                self.assistance_review = None;
                self.submit(Job::Rpc(Request::ReviewAssistance { id, allow }));
            }
            return announce;
        }
        let selected = self.pairing_draft.as_ref()
            .and_then(|draft| self.pending.iter().find(|pairing| pairing.id == draft.id))
            .or_else(|| self.pending.first());
        let Some(pending) = selected else {
            self.pairing_draft = None;
            return false;
        };
        if !self.pairing_draft.as_ref().is_some_and(|draft| draft.id == pending.id) {
            self.pairing_draft = Some(PairingDraft {
                id: pending.id.clone(),
                code: Default::default(),
                permissions: Permissions::CONTROL,
            });
        }
        let draft = self.pairing_draft.as_mut().unwrap();
        let announce = draft.code.announce_once();
        let can_reply = pending.waiting && !self.busy && !deploying;
        let temporary = pending.method == uu_core::device_auth::PairingMethod::TemporaryCode;
        let mut request = None;
        let closed = crate::pairing_ui::incoming_dialog(
            ctx, egui::Id::new(("background-device-pairing", &pending.id)),
            &pending.device.name, can_reply, |ui| {
                if !pending.waiting {
                    ui.spinner();
                    ui.label(uu_i18n::text("正在核验并保存设备身份…"));
                    return;
                }
                ui.collapsing(uu_i18n::text("公钥"), |ui| { ui.monospace(pending.device.id()); });
                ui.label(uu_i18n::text("输入控制端显示的配对码："));
                ui.add_enabled_ui(can_reply, |ui| {
                    draft.code.show(ui);
                    ui.horizontal_wrapped(|ui| {
                        super::sharing_ui::permissions(ui, &mut draft.permissions);
                    });
                    ui.weak(if temporary { uu_i18n::text("本次为临时配对。批准后撤销此前长期授权，仅允许这次串流，断开后必须重新配对。") } else { uu_i18n::text("批准后记住这台设备，以后连接不再输入配对码。") });
                    ui.horizontal_wrapped(|ui| {
                        if ui.add(crate::theme::secondary_button(uu_i18n::text("拒绝"))).clicked() {
                            request = Some(Request::Reject { id: pending.id.clone() });
                        }
                        let approval = draft.code.approve(draft.permissions);
                        if ui.add_enabled(approval.is_some(), crate::theme::primary_button(if temporary {
                            uu_i18n::text("允许本次串流")
                        } else { uu_i18n::text("允许并保存设备") })).clicked() {
                            if let Some(approval) = approval {
                                request = Some(Request::Approve {
                                    id: pending.id.clone(),
                                    code: approval.code.to_string(),
                                    permissions: approval.permissions,
                                });
                            }
                        }
                    });
                });
            },
        );
        if closed {
            request = Some(Request::Reject { id: pending.id.clone() });
        }
        if let Some(request) = request {
            draft.code.clear();
            self.submit(Job::Rpc(request));
        }
        announce
    }
    fn connections(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.add(crate::theme::secondary_button(uu_i18n::text("悬浮会话中心"))).clicked() {self.session_center_requested=true;}
            if ui.add(crate::theme::secondary_button(uu_i18n::text("实时消息"))).clicked() {self.chat_requested=true;}
            if self.connection_history.button(ui){self.submit(Job::HistoryRefresh);}
        });
        ui.add_space(8.);
        self.current_connections(ui);
    }
    fn current_connections(&mut self, ui: &mut egui::Ui) {
        if let Some(center) = self.session_center.clone() {
            let ctx = ui.ctx().clone();
            let actions = ui
                .add_enabled_ui(!self.busy, |ui| crate::host_sessions::show(ui, &center))
                .inner;
            for action in actions {
                let request = match action {
                    crate::host_sessions::Action::Request(request) => request,
                    crate::host_sessions::Action::ChooseFiles { session } => {
                        self.file_picker.request(session, false, &ctx);
                        continue;
                    }
                    crate::host_sessions::Action::ChooseFolder { session } => {
                        self.file_picker.request(session, true, &ctx);
                        continue;
                    }
                };
                if let Some(center) = &mut self.session_center {
                    match &request {
                        host_admin::Request::SetHostInput { policy } => {
                            center.input.policy = *policy
                        }
                        host_admin::Request::PauseHostInput { paused } => {
                            center.input.keyboard_mouse_paused = *paused;
                            center.input.manually_paused = *paused;
                        }
                        host_admin::Request::SessionPermissions { session, input } => {
                            if let Some(control) = center
                                .sessions
                                .iter_mut()
                                .find(|s| &s.id == session)
                                .and_then(|s| s.control.as_mut())
                            {
                                control.input = *input;
                            }
                        }
                        host_admin::Request::AllViewOnly => {
                            for control in center
                                .sessions
                                .iter_mut()
                                .filter_map(|s| s.control.as_mut())
                            {
                                control.input = Default::default();
                            }
                        }
                        _ => {}
                    }
                }
                self.submit(Job::Rpc(Request::Admin { request }));
            }
            return;
        }
        let Some(snapshot) = &self.snapshot else {
            ui.weak(uu_i18n::text("连接服务后显示当前会话。"));
            return;
        };
        if snapshot.connections.is_empty() {
            ui.weak(uu_i18n::text(
                "当前没有连接的会话。设备连接后，可在这里查看和管理会话。",
            ));
        } else {
            ui.label(uu_i18n::text("请更新并重启后台服务以使用悬浮会话中心。"));
        }
    }
}
struct Standalone {
    host_sessions: crate::host_sessions::Floating,
    sessions: super::sessions::Sessions,
    entry: Entry,
    host: super::sharing_ui::HostUi,
    appearance: super::theme::PreferenceWatch,
    plugins: super::plugin_ui::Manager,
    platform:super::platform::Platform,
}
impl eframe::App for Standalone {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        crate::boss_key::apply();
        self.appearance.poll(ctx);
        self.plugins.poll();
        self.entry.loaded_plugins=self.plugins.loaded_manifests();
        self.entry.plugin_preferences=self.plugins.service_preferences();
        ctx.request_repaint_after(Duration::from_millis(500));
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.entry.show(ui, &mut self.host, true);
            });
        });
        if self.entry.dialogs(ctx) {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Informational,
            ));
        }
        if self.entry.take_session_center() {self.host_sessions.open();}
        let summary=self.entry.session_summary(&self.host);
        self.host_sessions.show(ctx,summary,|ui|self.entry.session_center(ui,&mut self.host));
        if let Some(target) = self.entry.take_open() {
                if let Err(error) = std::env::current_exe().and_then(|exe| self.sessions.open(&exe, &target, self.platform.origin())) {
                    self.entry.feedback.error(super::ui_feedback::Scope::Services(5), error.to_string());
                }
        }
        self.platform.show(ctx);
        crate::boss_key::apply();
    }
}
struct ServicePairing {
    loaded: bool,
    method: u8,
    password_submitted: bool,
    password: zeroize::Zeroizing<String>,
    permissions: Permissions,
    key: String,
    name: String,
    key_permissions: Permissions,
}
impl Default for ServicePairing {
    fn default() -> Self {
        Self {
            loaded: false,
            method: 0,
            password_submitted: false,
            password: Default::default(),
            permissions: Permissions::CONTROL,
            key: String::new(),
            name: String::new(),
            key_permissions: Permissions::CONTROL,
        }
    }
}
impl ServicePairing {
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &TrustSnapshot,
        commands: &mut Vec<TrustRequest>,
    ) {
        if !self.loaded {
            self.permissions = snapshot
                .password_permissions
                .unwrap_or(Permissions::CONTROL);
            self.loaded = true;
        }
        ui.add_space(8.);
        super::pairing_ui::host_methods(ui,&mut self.method);
        if super::pairing_ui::host_code_settings(ui,self.method) {
        } else if self.method == 0 {
            ui.label(if snapshot.password_permissions.is_some() {
                uu_i18n::text("已设置安全连接密码")
            } else {
                uu_i18n::text("尚未设置安全连接密码")
            });
            ui.add(
                crate::theme::Input::new(&mut *self.password)
                    .password(true)
                    .char_limit(256)
                    .hint_text(uu_i18n::text("新的安全连接密码 · 8–256 字节")),
            );
            ui.horizontal_wrapped(|ui| {
                super::sharing_ui::permissions(ui, &mut self.permissions);
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        (8..=256).contains(&self.password.len()),
                        crate::theme::secondary_button(uu_i18n::text("保存安全连接密码")),
                    )
                    .clicked()
                {
                    commands.push(TrustRequest::Password {
                        password: Some(self.password.clone()),
                        permissions: self.permissions,
                    });
                    self.password_submitted = true;
                }
                if ui
                    .add_enabled(
                        snapshot.password_permissions.is_some(),
                        crate::theme::secondary_button(uu_i18n::text("移除安全连接密码")),
                    )
                    .clicked()
                {
                    commands.push(TrustRequest::Password {
                        password: None,
                        permissions: self.permissions,
                    });
                }
            });
        } else {
            ui.add_space(10.);
            ui.strong(uu_i18n::text("预先授权控制端公钥"));
            ui.add(
                crate::theme::Input::new(&mut self.name)
                    .char_limit(64)
                    .hint_text(uu_i18n::text("控制端名称")),
            );
            ui.add(
                crate::theme::Input::multiline(&mut self.key)
                    .char_limit(8192)
                    .desired_rows(2)
                    .hint_text(uu_i18n::text("粘贴 Eclipse 或 SSH Ed25519 公钥")),
            );
            ui.horizontal_wrapped(|ui| {
                super::sharing_ui::permissions(ui, &mut self.key_permissions);
            });
            if ui
                .add_enabled(
                    PublicDevice::from_public_key(&self.key, &self.name).is_ok(),
                    crate::theme::secondary_button(uu_i18n::text("添加授权公钥")),
                )
                .clicked()
            {
                if let Ok(device) = PublicDevice::from_public_key(&self.key, &self.name) {
                    commands.push(TrustRequest::Authorize {
                        device,
                        permissions: self.key_permissions,
                    });
                }
            }
            ui.collapsing(uu_i18n::text("本机公钥"), |ui| {
                ui.monospace(snapshot.device.id());
                if ui
                    .add(crate::theme::secondary_button(uu_i18n::text(
                        "复制本机公钥",
                    )))
                    .clicked()
                {
                    ui.ctx().copy_text(snapshot.device.export_public_key());
                }
            });
        }
        ui.add_space(10.);
        ui.strong(uu_i18n::text("已授权设备"));
        for peer in snapshot
            .peers
            .iter()
            .filter(|p| !p.revoked && p.inbound.is_some())
        {
            ui.horizontal_wrapped(|ui| {
                ui.label(&peer.device.name);
                let mut permission = peer.inbound.unwrap();
                if super::sharing_ui::permissions(ui, &mut permission) {
                    commands.push(TrustRequest::Authorize {
                        device: peer.device.clone(),
                        permissions: permission,
                    });
                }
                if ui
                    .add(crate::theme::secondary_button(uu_i18n::text("撤销授权")))
                    .clicked()
                {
                    commands.push(TrustRequest::Revoke {
                        peer: peer.device.id(),
                    });
                }
            });
        }
    }
}
pub(super) fn run() -> eframe::Result {
    run_manager(false)
}
fn run_manager(virtual_displays: bool) -> eframe::Result {
    let mut manager = Manager::new().map_err(|error| eframe::Error::AppCreation(error.into()))?;
    eframe::run_native(
        uu_i18n::text("Eclipse · 后台服务管理"),
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([850., 760.])
                .with_min_inner_size([640., 480.]),
            ..Default::default()
        },
        Box::new(move |cc| {
            super::setup_style(&cc.egui_ctx);
            let appearance = super::theme::PreferenceWatch::load_current(&cc.egui_ctx);
            if virtual_displays {
                manager.section = Section::VirtualDisplays;
            }
            Ok(Box::new(Standalone {
                host_sessions: Default::default(),
                sessions: Default::default(),
                platform:super::platform::Platform::new(cc,None,false),
                entry: Entry {
                    manager: Some(manager),
                    ..Default::default()
                },
                host: Default::default(),
                appearance,
                plugins: super::plugin_ui::Manager::new(uu_core::Config::from_env().ok().as_ref(),&cc.egui_ctx),
            }))
        }),
    )
}

/// Called on the sharing startup worker, never on the rendering thread.
pub(super) fn prepare_foreground_firewall(
    ports: uu_core::firewall::Ports,
) -> anyhow::Result<Option<String>> {
    let exe = std::env::current_exe()?;
    if let Ok(before) = uu_core::firewall::inspect(&exe, ports) {
        if before.rules.as_array().is_some_and(|r| !r.is_empty()) {
            return Ok(Some(before.message()));
        }
    }
    // Some organization policies also restrict ordinary-user inspection. The
    // elevated helper rechecks before deciding whether any rule may be created.
    if require_administrator().is_ok() {
        return Ok(Some(
            uu_core::firewall::ensure(&exe, ports)?.message(),
        ));
    }
    elevated(
        &exe,
        &format!("--configure-streaming-firewall {} {} {} {}", ports.service, ports.discovery, ports.ip_media.first, ports.ip_media.last),
    )?;
    let after = uu_core::firewall::inspect(&exe, ports)?;
    anyhow::ensure!(
        after.rules.as_array().is_some_and(|r| !r.is_empty()),
        "Firewall configuration was not visible after administrator repair"
    );
    Ok(Some(format!(
        "{}\n{}",
        uu_i18n::text("已由管理员配置防火墙"),
        after.message()
    )))
}

/// Each UAC action is launched through this GUI version. Management does not
/// depend on an adjacent CLI; install/import still use a verified complete set.
pub(super) fn dispatch() -> Option<eframe::Result> {
    let tray_args: Vec<_> = std::env::args_os().skip(1).collect();
    if tray_args.len() == 6 && tray_args[0] == "--tray-display-action" {
        let result = (|| -> anyhow::Result<bool> {
            require_administrator()?;
            let exe = std::env::current_exe()?;
            uu_core::service_admin::package::verify(
                exe.parent()
                    .ok_or_else(|| anyhow::anyhow!("application directory unavailable"))?,
                env!("UU_BUILD_COMMIT"),
            )?;
            let action = tray_args[1]
                .to_str()
                .and_then(crate::tray::DisplayAction::parse)
                .ok_or_else(|| anyhow::anyhow!("unknown tray display action"))?;
            let number = |i: usize| -> anyhow::Result<u32> {
                Ok(tray_args[i]
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid display number"))?
                    .parse()?)
            };
            let hdr = number(5)?;
            anyhow::ensure!(hdr <= 1, "invalid HDR flag");
            let spec = uu_core::virtual_display::Spec {
                width: number(2)?,
                height: number(3)?,
                refresh_millihz: number(4)?,
                hdr: hdr == 1,
            };
            spec.validate()?;
            crate::tray_displays::execute(
                action,
                spec,
                crate::virtual_display_ui::LocalOwner::Background,
            )
        })();
        match result {
            Ok(keep) => std::process::exit(10 + u32::from(keep) as i32),
            Err(error) => {
                let unknown = error
                    .downcast_ref::<uu_core::service_admin::SubmittedUnknown>()
                    .is_some();
                show_error(&format!("{error:#}"));
                std::process::exit(if unknown { 12 } else { 1 });
            }
        }
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 5 && args[0] == "--configure-streaming-firewall" {
        let result = (|| -> anyhow::Result<()> {
            require_administrator()?;
            let exe = std::env::current_exe()?;
            uu_core::service_admin::package::verify(
                exe.parent()
                    .ok_or_else(|| anyhow::anyhow!("cannot determine package directory"))?,
                env!("UU_BUILD_COMMIT"),
            )?;
            let port = |index: usize| -> anyhow::Result<u16> {
                Ok(args[index].to_str().ok_or_else(|| anyhow::anyhow!("invalid firewall port"))?.parse()?)
            };
            let ports = uu_core::firewall::Ports {
                service: port(1)?,
                discovery: port(2)?,
                ip_media: uu_core::stream_ports::UdpRange { first: port(3)?, last: port(4)? },
            };
            uu_core::firewall::ensure(&exe, ports)?;
            Ok(())
        })();
        if let Err(error) = result {
            show_error(&format!("Firewall: {error:#}"));
            std::process::exit(1);
        }
        return Some(Ok(()));
    }
    if args == ["--prepare-virtual-display-driver"] {
        let result = (|| -> anyhow::Result<()> {
            require_administrator()?;
            let exe = std::env::current_exe()?;
            uu_core::service_admin::package::verify(
                exe.parent()
                    .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("无法确定安装包目录")))?,
                env!("UU_BUILD_COMMIT"),
            )?;
            uu_core::virtual_display::prepare()?;
            Ok(())
        })();
        if let Err(error) = result {
            let error = format!("{error:#}");
            show_error(&uu_i18n::format!("准备虚拟显示器失败：{error}"));
            std::process::exit(1);
        }
        return Some(Ok(()));
    }
    if args.len() == 2 && args[0] == "--install-virtual-display-driver" {
        let result =
            super::virtual_display_install::install_downloaded(std::path::Path::new(&args[1]));
        if let Err(error) = result {
            show_error(&uu_i18n::format!("安装虚拟显示器驱动失败：{error}"));
            std::process::exit(1);
        }
        return Some(Ok(()));
    }
    if args == ["--manage-background-service"] || args == ["--manage-virtual-displays"] {
        let result = run_manager(args == ["--manage-virtual-displays"]);
        if let Err(error) = &result {
            show_error(&uu_i18n::format!("无法打开后台服务管理：{error}"));
        }
        return Some(result);
    }
    let virtual_displays = args == ["--open-virtual-display-manager"];
    let opening = args == ["--open-background-service-manager"] || virtual_displays;
    let defer_if_busy=args.len()==5&&args[4]=="--defer-if-busy";
    let action = if (args.len() == 4 || defer_if_busy)
        && args[0] == "--background-service-action"
        && args[2] == "--source-data"
    {
        args[1]
            .to_str()
            .filter(|s| matches!(*s, "install" | "import-plugins"))
    } else {
        None
    };
    if !opening && action.is_none() {
        return None;
    }
    let result = (|| -> anyhow::Result<()> {
        let exe = std::env::current_exe()?;
        if opening {
            std::process::Command::new(exe)
                .arg(if virtual_displays {
                    "--manage-virtual-displays"
                } else {
                    "--manage-background-service"
                })
                .spawn()?;
        } else if let Some(action) = action {
            require_administrator()?;
            use std::os::windows::process::CommandExt;
            uu_core::service_admin::package::verify(
                exe.parent()
                    .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::format!("无法确定安装包目录")))?,
                env!("UU_BUILD_COMMIT"),
            )?;
            if defer_if_busy && !automatic_restart_ready()? {std::process::exit(10);}
            let mut command = std::process::Command::new(exe.with_file_name("eclipse-cli.exe"));
            command
                .args(["service", action, "--source-data"])
                .arg(&args[3]);
            if defer_if_busy { command.arg("--defer-if-busy"); }
            let output = command.creation_flags(0x08000000).output()?;
            if let Some(code) = output.status.code() {
                use uu_core::service_admin::deployment::{DEFERRED_HOST, DEFERRED_INSTALLATION, SUPERSEDED};
                if [DEFERRED_HOST, DEFERRED_INSTALLATION, SUPERSEDED].contains(&code) { std::process::exit(code); }
            }
            anyhow::ensure!(
                output.status.success(),
                "{}",
                uu_i18n::format!(
                    "后台服务操作失败（{}）：\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            );
        }
        Ok(())
    })();
    if let Err(error) = result {
        show_error(&format!("{error:#}"));
        std::process::exit(1);
    }
    Some(Ok(()))
}
fn show_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(message).as_ptr(),
            wide(uu_i18n::text("Eclipse · 后台服务")).as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (
        Manager,
        mpsc::SyncSender<Event>,
        mpsc::Receiver<Job>,
        Arc<AtomicBool>,
    ) {
        let (sender, jobs) = mpsc::sync_channel(8);
        let (send, events) = mpsc::sync_channel(16);
        let stop = Arc::new(AtomicBool::new(false));
        (
            Manager::empty(sender, events, stop.clone()),
            send,
            jobs,
            stop,
        )
    }
    fn state(ready: bool, settings: Sharing) -> Event {
        Event::State {
            state: SERVICE_RUNNING,
            build: None,
            response: Ok(Response::Status {
                ready,
                keep_virtual_displays: Some(true),
                endpoints: vec![],
                pending: vec![],
                assistance_review: None,
                assistance_notice: None,
                snapshot: host_admin::Snapshot {
                    own_permissions: Permissions::CONTROL,
                    connections: vec![],
                    server: Some(host_admin::ServerSettings {
                        active: settings.clone(),
                        saved: settings,
                        revision: "a".repeat(64),
                        monitors: vec![],
                        portal: false,
                    }),
                },
            }),
        }
    }

    #[test]
    fn pairing_prompt_outside_pairing_tab_requires_the_ready_owner() {
        let (mut manager, send, jobs, _stop) = fixture();
        let mut update = state(true, Sharing::default());
        let Event::State { response: Ok(Response::Status { pending, .. }), .. } = &mut update else { unreachable!() };
        pending.push(uu_core::service_admin::Pairing {
            id: "incoming".into(), device: PublicDevice { name: "Fixture controller".into(), public_key: "a1".repeat(32) },
            method: uu_core::device_auth::PairingMethod::Code, waiting: true,
        });
        send.send(update).unwrap();
        manager.poll();
        manager.section = Section::Input;
        let owner = "a".repeat(64);
        manager.expected_profile = Some(owner.clone());
        manager.allow_legacy_profile = false;
        manager.build = Some(BuildStatus {
            state: SERVICE_RUNNING, process_id: 42, installed: None, running: None,
            running_error: None, profile: Some("b".repeat(64)),
        });
        let mut entry = Entry { manager: Some(manager), ..Default::default() };
        let ctx = egui::Context::default();
        let draw = |entry: &mut Entry| {
            let mut announced = false;
            let output = ctx.run(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(620.0, 440.0))),
                ..Default::default()
            }, |ctx| { announced |= entry.dialogs(ctx); });
            (drawn_text(&output), announced)
        };
        let title = uu_i18n::format!("{} 希望连接本机", "Fixture controller");
        let (text, announced) = draw(&mut entry);
        assert!(!announced && !text.contains(&title));
        let manager = entry.manager.as_mut().unwrap();
        manager.build.as_mut().unwrap().profile = Some(owner);
        manager.ready = false;
        let (text, announced) = draw(&mut entry);
        assert!(!announced && !text.contains(&title));
        entry.manager.as_mut().unwrap().ready = true;
        assert!(draw(&mut entry).1);
        let (text, announced) = draw(&mut entry);
        assert!(!announced && text.contains(&title));
        assert!(jobs.try_recv().is_err());
    }

    #[test]
    fn tray_management_selection_survives_service_manager_initialization() {
        let ctx=egui::Context::default();let mut entry=Entry::default();
        entry.open_virtual_displays(&ctx);
        assert_eq!(entry.requested_section,Some(Section::VirtualDisplays));
        let (manager,_send,_jobs,_stop)=fixture();
        entry.manager=Some(manager);
        entry.poll(&ctx,&mut Default::default());
        assert_eq!(entry.manager.as_ref().unwrap().section,Section::VirtualDisplays);
        assert!(entry.requested_section.is_none());
        entry.open_pairing();
        assert_eq!(entry.manager.as_ref().unwrap().section,Section::Pairing);
    }
    #[test]
    fn service_readiness_and_lost_connection_control_the_online_state() {
        let (manager, send, _jobs, _stop) = fixture();
        let mut entry = Entry {
            manager: Some(manager),
            ..Default::default()
        };
        send.send(state(false, Sharing::default())).unwrap();
        entry.manager.as_mut().unwrap().poll();
        assert!(
            !entry.online(),
            "SCM running alone is not a ready streaming service"
        );
        send.send(state(true, Sharing::default())).unwrap();
        entry.manager.as_mut().unwrap().poll();
        assert!(entry.online());
        assert_eq!(entry.keep_displays(), Some(true));
        send.send(Event::State {
            state: SERVICE_STOPPED,
            build: None,
            response: Err("generated stopped service".into()),
        })
        .unwrap();
        entry.manager.as_mut().unwrap().poll();
        assert!(!entry.online());
        assert_eq!(entry.keep_displays(), None);
        assert!(
            entry.manager.as_ref().unwrap().snapshot.is_none(),
            "offline configuration must never be replaced with a local user's host configuration"
        );
    }
    #[test]
    fn service_refresh_preserves_drafts_and_conflicts_while_closing_only_retires_the_gui_worker() {
        let (mut manager, send, jobs, stop) = fixture();
        send.send(state(true, Sharing::default())).unwrap();
        manager.poll();
        manager.draft.audio = false;
        manager.dirty = true;
        let mut elsewhere = Sharing::default();
        elsewhere.name = "Another manager".into();
        send.send(state(true, elsewhere)).unwrap();
        manager.poll();
        assert!(!manager.draft.audio);
        assert_ne!(manager.draft.name, "Another manager");
        manager.save(false);
        let Job::Rpc(Request::Admin {
            request:
                host_admin::Request::Save {
                    revision,
                    settings,
                    restart,
                },
        }) = jobs.try_recv().unwrap()
        else {
            panic!("save must go to the service")
        };
        assert_eq!(revision, "a".repeat(64));
        assert!(!settings.audio);
        assert!(!restart);
        assert!(manager.busy);
        send.send(Event::Trust {
            completed: false,
            result: Err("generated periodic inspection".into()),
        })
        .unwrap();
        manager.poll();
        assert!(
            manager.busy,
            "a periodic inspection is not a save completion"
        );
        send.send(Event::Done(Err("generated revision conflict".into())))
            .unwrap();
        manager.poll();
        assert!(manager.dirty);
        assert!(!manager.busy);
        send.send(state(true, Sharing::default())).unwrap();
        manager.poll();
        let message = manager
            .feedback
            .current(&crate::ui_feedback::Scope::Services(0))
            .expect("completion message");
        assert_eq!(message.text, "generated revision conflict");
        assert_eq!(message.kind, crate::ui_feedback::Kind::Error);
        drop(manager);
        assert!(stop.load(Ordering::Acquire));
        assert!(
            matches!(jobs.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
            "closing a GUI must not enqueue stop or restart"
        );
    }
    #[test]
    fn service_failures_keep_their_type_and_original_tab_without_matching_message_words() {
        let message = "generated revision conflict".to_owned();
        let events = [
            Event::Done(Err(message.clone())),
            Event::Done(Ok(Response::Error { message: message.clone() })),
            Event::Done(Ok(Response::Admin {
                response: host_admin::Response::Error { message: message.clone() },
            })),
            Event::Plugins { completed: true, result: Err(message.clone()) },
            Event::Plugins { completed: true, result: Ok(Response::Error { message: message.clone() }) },
            Event::Trust { completed: true, result: Err(message.clone()) },
            Event::Trust { completed: true, result: Ok(Response::Error { message: message.clone() }) },
            Event::Connections { completed: true, result: Err(message.clone()) },
            Event::Connections { completed: true, result: Ok(Response::Error { message: message.clone() }) },
        ];
        for event in events {
            let (mut manager, send, _jobs, _stop) = fixture();
            manager.busy = true;
            manager.dirty = true;
            manager.job_section = Some(Section::AudioVideo);
            manager.section = Section::VirtualDisplays;
            send.send(event).unwrap();
            manager.poll();
            assert!(!manager.busy);
            assert!(manager.dirty);
            let notice = manager.feedback.current(&crate::ui_feedback::Scope::Services(2)).unwrap();
            assert_eq!(notice.text, message);
            assert_eq!(notice.kind, crate::ui_feedback::Kind::Error);
            assert!(manager.feedback.current(&crate::ui_feedback::Scope::Services(6)).is_none());
        }
    }
    #[test]
    fn background_refresh_never_locks_service_controls() {
        let (mut manager, _send, jobs, _stop) = fixture();
        manager.submit(Job::Refresh);
        assert!(!manager.busy, "refresh has no completion event and must stay background");
        assert!(matches!(jobs.try_recv(), Ok(Job::Refresh)));

        manager.busy = true;
        manager.submit(Job::Refresh);
        assert!(manager.busy, "a background refresh must not clear a real foreground operation");
        assert!(matches!(jobs.try_recv(), Ok(Job::Refresh)));
    }
    #[test]
    fn firewall_result_stays_on_its_own_tab_and_is_informational() {
        let (mut manager, send, jobs, _stop) = fixture();
        manager.section = Section::Management;
        manager.submit(Job::Rpc(Request::Firewall { repair: false }));
        assert!(matches!(jobs.try_recv(), Ok(Job::Rpc(Request::Firewall { repair: false }))));
        manager.section = Section::Connections;
        send.send(Event::Done(Ok(Response::Firewall {
            message: "已检查防火墙：Generated result".into(),
        })))
        .unwrap();
        manager.poll();
        let message = manager
            .feedback
            .current(&crate::ui_feedback::Scope::Services(0))
            .expect("firewall result belongs to the service-management tab");
        assert_eq!(message.kind, crate::ui_feedback::Kind::Info);
        assert!(
            manager
                .feedback
                .current(&crate::ui_feedback::Scope::Services(5))
                .is_none(),
            "a firewall result must not appear above another service tab"
        );
    }
    #[test]
    fn unified_service_controls_and_long_notices_fit_narrow_columns() {
        for width in [340., 560.] {
            let (mut manager, send, _jobs, _stop) = fixture();
            send.send(state(true, Sharing::default())).unwrap();
            manager.poll();
            manager.feedback.error(
                crate::ui_feedback::Scope::Services(0),
                "Generated long service detail ".repeat(16),
            );
            let mut entry = Entry {
                manager: Some(manager),
                ..Default::default()
            };
            let mut host = super::super::sharing_ui::HostUi::default();
            let ctx = egui::Context::default();
            crate::theme::apply_appearance(
                &ctx,
                egui::ThemePreference::Dark,
                crate::theme::COLOR_THEMES[0],
            );
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 1000.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let right = ui.max_rect().right();
                        entry.show(ui, &mut host, true);
                        assert!(ui.min_rect().right() <= right + 1.);
                    });
                },
            );
            let text = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text.galley.text())
                    } else {
                        None
                    }
                })
                .collect::<String>();
            for action in ["重新部署服务", "停止服务", "虚拟显示器"] {
                assert!(
                    text.contains(uu_i18n::text(action)),
                    "missing service control: {action}"
                );
            }
        }
    }

    fn drawn_text(output: &egui::FullOutput) -> String {
        fn visit(shape: &egui::Shape, output: &mut String) {
            match shape {
                egui::Shape::Text(text) => output.push_str(text.galley.text()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, output);
                    }
                }
                _ => {}
            }
        }
        let mut text = String::new();
        for shape in &output.shapes {
            visit(&shape.shape, &mut text);
        }
        text
    }
    fn draw_service(entry: &mut Entry, host: &mut super::super::sharing_ui::HostUi, ctx: &egui::Context) -> String {
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000., 1400.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    entry.show(ui, host, true);
                });
            },
        );
        drawn_text(&output)
    }
    #[test]
    fn service_status_card_is_only_rendered_in_the_service_management_tab() {
        let (mut manager, send, _jobs, _stop) = fixture();
        send.send(state(false, Sharing::default())).unwrap();
        manager.poll();
        manager.section = Section::Management;
        let mut entry = Entry { manager: Some(manager), ..Default::default() };
        let mut host = super::super::sharing_ui::HostUi::default();
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let service = draw_service(&mut entry, &mut host, &ctx);
        assert!(service.contains(uu_i18n::text("Eclipse 服务")));
        assert!(service.contains(uu_i18n::text("未就绪")));
        entry.manager.as_mut().unwrap().section = Section::Input;
        let input = draw_service(&mut entry, &mut host, &ctx);
        assert!(input.contains(uu_i18n::text("服务管理")));
        assert!(!input.contains(uu_i18n::text("Eclipse 服务")));
        assert!(!input.contains(uu_i18n::text("未就绪")));
    }

    struct Harness {
        manager: Manager,
        send: mpsc::SyncSender<Event>,
        jobs: mpsc::Receiver<Job>,
        ctx: egui::Context,
        labels: Vec<(String, egui::Pos2)>,
    }
    impl Harness {
        fn new() -> Self {
            let (mut manager, send, jobs, _) = fixture();
            send.send(state(true, Sharing::default())).unwrap();
            send.send(Event::Trust {
                completed: false,
                result: Ok(Response::Trust {
                    snapshot: TrustSnapshot {
                        device: PublicDevice {
                            name: "Generated service".into(),
                            public_key: "ab".repeat(32),
                        },
                        peers: vec![],
                        password_permissions: None,
                    },
                }),
            })
            .unwrap();
            send.send(Event::Connections {
                completed: false,
                result: Ok(Response::Connections {
                    snapshot: uu_core::service_admin::connections::Snapshot {
                        imported: None,
                        revision: "service-revision".into(),
                        entries: vec![],
                        restart_required: false,
                    },
                }),
            })
            .unwrap();
            manager.poll();
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx);
            Self {
                manager,
                send,
                jobs,
                ctx,
                labels: vec![],
            }
        }
        fn frame(&mut self, events: Vec<egui::Event>) {
            self.manager.poll();
            let output = self.ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000., 1400.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| { self.manager.show_tabs(ui); self.manager.show_body(ui); });
                },
            );
            fn visit(shape: &egui::Shape, labels: &mut Vec<(String, egui::Pos2)>) {
                match shape {
                    egui::Shape::Text(t) => labels.push((
                        t.galley.text().into(),
                        t.pos + t.galley.rect.center().to_vec2(),
                    )),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            visit(shape, labels);
                        }
                    }
                    _ => {}
                }
            }
            self.labels.clear();
            for shape in output.shapes {
                visit(&shape.shape, &mut self.labels);
            }
        }
        fn has(&self, label: &str) -> bool {
            self.labels.iter().any(|(text, _)| text == label)
        }
        fn click(&mut self, label: &str) {
            self.frame(vec![]);
            self.frame(vec![]);
            let pos = self
                .labels
                .iter()
                .find(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("missing service control: {label}"))
                .1;
            let event = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![egui::Event::PointerMoved(pos), event(true)]);
            self.frame(vec![event(false)]);
            self.frame(vec![]);
        }
    }
    #[test]
    fn service_tabs_keep_authority_and_pairing_forms_in_their_own_sections() {
        let mut h = Harness::new();
        h.frame(vec![]);
        h.frame(vec![]);
        assert!(!h.has("IP 直连"));
        h.click("连接服务");
        assert!(h.has("IP 直连"));
        assert!(h.has("＋ 添加服务器"));
        let y = |name: &str| h.labels.iter().find(|(label, _)| label == name).unwrap().1.y;
        assert!(y("IP 直连") < y("TURN 服务器"));
        assert!(y("TURN 服务器") < y("社区网络"));
        h.click("配对设置");
        assert!(h.has("设备名称"));
        assert!(h.has("密码配对"));
        assert!(!h.has("添加授权公钥"));
        h.manager.pairing.password = zeroize::Zeroizing::new("generated-password".into());
        h.click("公钥配对");
        assert!(h.has("添加授权公钥"));
        assert!(!h.has("保存安全连接密码"));
        assert_eq!(&*h.manager.pairing.password, "generated-password");
        h.click("PIN 码配对");
        assert!(h.has("PIN 由控制端在连接时生成，无需在这里预先设置。请保持服务运行，收到请求时会弹出配对窗口。"));
        assert!(!h.has("保存安全连接密码"));
        h.click("临时 PIN 码");
        assert!(h.has("选择临时配对会撤销该控制端此前的长期授权。"));
        assert_eq!(&*h.manager.pairing.password, "generated-password");
        h.click("串流参数");
        h.click("音频 / 视频");
        assert!(!h.has("设备名称"));
        h.click("输入");
        assert!(!h.has("密码配对"));
        assert!(!h.has("TURN 服务器"));
        h.click("虚拟显示器");
        assert!(!h.has("虚拟显示器上限"));
        assert!(h.has("＋"));
        assert!(!h.has("管理虚拟显示器"));
        assert!(!h.has("管理对象"));
    }
    #[test]
    fn empty_session_list_keeps_the_section_and_explains_the_empty_state() {
        let mut h = Harness::new();
        h.frame(vec![]);
        assert!(h.has("会话"));
        assert!(h.has("当前没有连接的会话。设备连接后，可在这里查看和管理会话。"));
        assert!(!h.has("已连接 0 个会话"));
    }
    #[test]
    fn service_connection_form_shows_only_account_enrollment() {
        let mut h = Harness::new();
        h.manager.service_connections.servers.join_mut().open();
        let _ = h.ctx.run(Default::default(), |ctx| h.manager.service_connections.servers.dialogs(ctx, None));
        let output = h.ctx.run(Default::default(), |ctx| h.manager.service_connections.servers.dialogs(ctx, None));
        let labels = drawn_text(&output);
        assert!(labels.contains("账号密码"));
        assert!(!labels.contains("接入码") && !labels.contains("访问令牌"));
        assert!(matches!(h.jobs.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn dht_save_in_connections_uses_the_local_profile_and_owner_worker() {
        let mut h=Harness::new();
        h.manager.section=Section::Connections;
        h.manager.client_config=Some(uu_core::Config { data_dir:std::env::temp_dir().join("unused-dht-ui-profile"),
            state_dir:std::env::temp_dir().join("unused-dht-ui-state"),signaling_host:String::new() });
        h.click("启用社区 DHT 共享");
        h.click("保存并重启服务");
        let Ok(Job::SaveWithBootstrap {config,save:host_admin::Request::Save{settings,restart:true,..}})=h.jobs.try_recv()
            else { panic!("expected synchronized DHT configuration before restarting"); };
        assert_eq!(config.data_dir,h.manager.client_config.as_ref().unwrap().data_dir);
        assert!(settings.mesh_enabled() && settings.community_mesh.is_empty());
    }
    #[test]
    fn restart_with_no_streams_applies_from_the_current_settings_tab() {
        for section in [Section::Input,Section::AudioVideo,Section::Encoder,Section::Connections] {
            let mut h=Harness::new();h.manager.section=section;
            h.click("保存并重启服务");
            assert_eq!(h.manager.section,section);
            assert!(h.manager.confirm.is_none());
            assert!(!h.has("确认继续"));
            assert!(matches!(h.jobs.try_recv(),Ok(Job::Rpc(Request::Admin{request:host_admin::Request::Save{restart:true,..}}))));
        }
    }
    fn active_stream(manager:&mut Manager) {
        manager.snapshot.as_mut().unwrap().connections.push(host_admin::Connection {
            id:"generated".into(),peer:"generated-peer".into(),name:"Generated stream".into(),
            status:"streaming".into(),permissions:Permissions::CONTROL,
        });
    }
    #[test]
    fn active_restart_confirms_on_current_tab_and_cancel_keeps_the_draft() {
        let mut h=Harness::new();h.manager.section=Section::Encoder;active_stream(&mut h.manager);
        h.manager.draft.audio=false;h.manager.dirty=true;
        h.click("保存并重启服务");
        assert!(h.manager.confirm.is_some());assert_eq!(h.manager.section,Section::Encoder);
        assert!(h.has("此操作会断开当前 1 个串流会话。"));
        assert!(matches!(h.jobs.try_recv(),Err(mpsc::TryRecvError::Empty)));
        h.click("取消");
        assert!(h.manager.confirm.is_none());assert!(!h.manager.draft.audio);assert!(h.manager.dirty);
        assert!(matches!(h.jobs.try_recv(),Err(mpsc::TryRecvError::Empty)));
    }
    #[test]
    fn unknown_stream_count_confirms_and_zero_count_never_shows_a_zero_warning() {
        let mut h=Harness::new();h.manager.section=Section::Connections;h.manager.snapshot=None;
        h.manager.request_action(Confirmation::Update);h.frame(vec![]);h.frame(vec![]);
        assert!(h.has("无法确认当前连接数；此操作可能会断开正在进行的串流。"));
        h.send.send(state(true,Sharing::default())).unwrap();h.frame(vec![]);
        assert!(h.manager.confirm.is_none());assert!(matches!(h.manager.deployment,Some(Deployment::Install)));
    }
    fn generated_plugin()->uu_plugin_sdk::Manifest {
        uu_plugin_sdk::Manifest{api_version:1,sdk_id:uu_plugin_sdk::SDK_ID.into(),id:"fixture".into(),name:"Generated extension".into(),version:"1".into(),library:"fixture.dll".into(),library_sha256:"a".repeat(64),data_files:vec![]}
    }
    #[test]
    fn only_loaded_plugins_appear_and_technical_errors_stay_in_diagnostics() {
        let mut h=Harness::new();h.manager.section=Section::Connections;
        h.manager.apply_plugin_snapshot(PluginSnapshot{directory:"generated/private/plugin/path".into(),plugins:vec![uu_core::service_admin::PluginInfo {
            id:"fixture".into(),name:"Generated extension".into(),version:"1".into(),enabled:false,compatible:false,error:"generated SDK mismatch detail".into(),preferences:Default::default(),
        }]});
        h.frame(vec![]);h.frame(vec![]);
        assert!(!h.has("后台插件"));assert!(!h.has("Generated extension"));
        assert!(!h.has("generated/private/plugin/path"));assert!(!h.has("generated SDK mismatch detail"));
        h.manager.loaded_plugins=vec![generated_plugin()];h.frame(vec![]);h.frame(vec![]);
        assert!(h.has("Generated extension"));assert!(h.has("完成配置"));
        assert!(!h.has("generated/private/plugin/path"));assert!(!h.has("generated SDK mismatch detail"));
        h.click("诊断详情");assert!(h.has("generated SDK mismatch detail"));
        h.manager.loaded_plugins.clear();h.frame(vec![]);assert!(!h.has("Generated extension"));
    }
    #[test]
    fn client_only_update_keeps_the_service_and_its_plugins() {
        let (mut manager, send, jobs, _stop) = fixture();
        send.send(state(true, Sharing::default())).unwrap();
        manager.poll();
        let candidate = update_package();
        manager.build = Some(BuildStatus { state:SERVICE_RUNNING, process_id:42,
            installed:Some(BuildVersion { revision:"a".repeat(40), service_version:candidate.service_version.clone(),
                source_committed_at:Some("2000-01-01T00:00:00+00:00".into()),
                built_at_utc:Some("2000-01-01T00:00:00+00:00".into()), ..Default::default() }), running:None, running_error:None, profile:None });
        let mut entry = Entry { manager:Some(manager), automatic_sync_enabled:true, ..Default::default() };
        entry.schedule_automatic_sync_for(Some(&candidate));
        assert!(entry.deployment.is_none() && jobs.try_recv().is_err());
    }

    #[test]
    fn automatic_update_waits_for_idle_and_never_repeats_an_authorization_attempt() {
        let (mut manager,send,_jobs,_stop)=fixture();send.send(state(true,Sharing::default())).unwrap();manager.poll();
        manager.build=Some(BuildStatus{state:SERVICE_RUNNING,process_id:42,installed:Some(BuildVersion{revision:"a".repeat(40), service_version:Some("0.25.7".into()),source_committed_at:Some("2000-01-01T00:00:00+00:00".into()),built_at_utc:Some("2000-01-01T00:00:00+00:00".into()), ..Default::default() }),running:None,running_error:None,profile:None});
        active_stream(&mut manager);
        let mut entry=Entry{manager:Some(manager),automatic_sync_enabled:true,..Default::default()};
        let package=update_package();
        entry.schedule_automatic_sync_for(Some(&package));assert!(entry.deployment.is_none());
        entry.manager.as_mut().unwrap().snapshot.as_mut().unwrap().connections.clear();
        entry.schedule_automatic_sync_for(Some(&package));assert!(matches!(entry.deployment.take(),Some(Deployment::Install)));
        entry.schedule_automatic_sync_for(Some(&package));assert!(entry.deployment.is_none());
    }
    #[test]
    fn another_configuration_is_read_only_and_never_automatically_redeployed() {
        let (mut manager,send,jobs,_stop)=fixture();send.send(state(true,Sharing::default())).unwrap();manager.poll();
        manager.expected_profile=Some("a".repeat(64));manager.allow_legacy_profile=false;
        manager.build=Some(BuildStatus{state:SERVICE_RUNNING,process_id:42,installed:Some(BuildVersion{revision:"b".repeat(40),..Default::default()}),running:None,running_error:None,profile:Some("c".repeat(64))});
        let mut entry=Entry{manager:Some(manager),automatic_sync_enabled:true,..Default::default()};
        assert!(!entry.online());assert_eq!(entry.keep_displays(),None);
        entry.schedule_automatic_sync();assert!(entry.deployment.is_none());assert!(jobs.try_recv().is_err());
        entry.manager.as_mut().unwrap().build.as_mut().unwrap().profile=None;
        entry.schedule_automatic_sync();assert!(entry.deployment.is_none(),"a historical service must be activated explicitly");
        entry.manager.as_mut().unwrap().build.as_mut().unwrap().profile=Some("a".repeat(64));
        assert!(entry.online());assert_eq!(entry.keep_displays(),Some(true));
    }
    #[test]
    fn opening_only_starts_an_owned_stopped_service_once() {
        let (mut manager,_send,jobs,_stop)=fixture();
        manager.checked=true;
        manager.state=SERVICE_STOPPED;
        let mut entry=Entry{manager:Some(manager),..Default::default()};
        entry.schedule_automatic_start();
        assert!(jobs.try_recv().is_err(),"disabled startup must leave the service stopped");
        entry.automatic_start_enabled=true;
        entry.schedule_automatic_start();
        assert!(matches!(jobs.try_recv(),Ok(Job::Start)));
        entry.manager.as_mut().unwrap().busy=false;
        entry.schedule_automatic_start();
        assert!(jobs.try_recv().is_err(),"a manual stop must not be undone by the next poll");

        let (mut manager,_send,jobs,_stop)=fixture();
        manager.checked=true;manager.state=SERVICE_STOPPED;
        manager.expected_profile=Some("a".repeat(64));manager.allow_legacy_profile=false;
        let mut entry=Entry{manager:Some(manager),automatic_start_enabled:true,..Default::default()};
        entry.schedule_automatic_start();
        assert!(jobs.try_recv().is_err(),"opening another profile must not claim the machine service");
        assert!(!entry.automatic_start_checked,"unknown ownership must wait for its first confirmed snapshot");
        entry.manager.as_mut().unwrap().build=Some(BuildStatus{state:SERVICE_STOPPED,process_id:0,installed:Some(BuildVersion{revision:env!("UU_BUILD_COMMIT").into(),..Default::default()}),running:None,running_error:None,profile:Some("a".repeat(64))});
        entry.schedule_automatic_start();
        assert!(matches!(jobs.try_recv(),Ok(Job::Start)),"a bound portable profile can start its matching service without automatic deployment");
    }
    #[test]
    fn disabling_startup_cancels_only_unsubmitted_automatic_deployment() {
        let mut entry=Entry{automatic_job:true,deployment:Some(Deployment::Install),..Default::default()};
        entry.set_loaded_plugins(Vec::new(),None,false);
        assert!(entry.deployment.is_none());
        entry.deployment=Some(Deployment::Install);
        entry.set_loaded_plugins(Vec::new(),None,false);
        assert!(matches!(entry.deployment,Some(Deployment::Install)),"manual deployment remains available");
    }
    #[test]
    fn first_install_toggle_works_before_a_service_profile_exists() {
        let (mut manager, _send, jobs, _stop) = fixture();
        manager.checked = true;
        manager.state = 0;
        manager.expected_profile = Some("a".repeat(64));
        manager.allow_legacy_profile = false;
        manager.build = None;
        assert!(!manager.owns_profile());
        assert!(!manager.has_other_profile());
        let mut entry = Entry { manager: Some(manager), ..Default::default() };
        entry.toggle();
        assert!(matches!(entry.deployment, Some(Deployment::Install)));
        assert!(jobs.try_recv().is_err(), "first installation must use the package deployment path");
    }
    #[test]
    fn configuration_conflict_requires_an_installed_service_and_a_different_known_profile() {
        let (mut manager, _send, _jobs, _stop) = fixture();
        manager.expected_profile = Some("a".repeat(64));
        manager.allow_legacy_profile = false;
        for state in [0, SERVICE_STOPPED, SERVICE_RUNNING] {
            manager.state = state;
            manager.build = None;
            assert!(!manager.has_other_profile());
            manager.build = Some(BuildStatus { state, process_id: 0, installed: None,
                running: None, running_error: None, profile: None });
            assert!(!manager.has_other_profile());
            manager.build.as_mut().unwrap().profile = Some("b".repeat(64));
            assert_eq!(manager.has_other_profile(), state != 0);
            manager.build.as_mut().unwrap().profile = Some("a".repeat(64));
            assert!(!manager.has_other_profile());
            assert!(manager.owns_profile());
        }
    }
    #[test]
    fn automatic_update_preserves_temporary_displays_and_unfinished_preparation() {
        use uu_core::virtual_display::{Display,LeaseId,Owner,Spec,Status,preparation};
        let mut status=Status{supported:true,driver_present:true,available_slots:1,leased:0,allocated:0,keep_after_stream:false,limit:2,supports_lifetimes:true,supports_configuration:true,supports_catalog:true,on_demand:false,supports_replace:false,explanation:String::new(),install_url:String::new(),preparation:None};
        let display=Display{id:LeaseId(uuid::Uuid::new_v4()),owner:Owner::Manual,spec:Spec::default(),actual:None,name:"Generated".into(),source:"generated-source".into(),active:true,detached:false,persistent:false,enabled:true,restore_layout:true,cleanup_pending:false,last_error:None,replaced_display:None};
        let response=|status:Status,displays|Response::VirtualDisplay{response:uu_core::native_virtual_display::Response::Snapshot{status,displays,slots:vec![]}};
        assert!(!automatic_restart_safe(&Response::Applied));
        assert!(automatic_restart_safe(&response(status.clone(),vec![])));
        assert!(!automatic_restart_safe(&response(status.clone(),vec![display.clone()])));
        assert!(automatic_restart_safe(&response(status.clone(),vec![Display{persistent:true,..display.clone()}])));
        assert!(automatic_restart_safe(&response(status.clone(),vec![Display{enabled:false,active:false,..display.clone()}])),"disabled temporary definitions own no hardware and must not block an idle update");
        assert!(!automatic_restart_safe(&response(status.clone(),vec![Display{persistent:true,cleanup_pending:true,..display}])));
        status.preparation=Some(preparation::Status{phase:preparation::Phase::RecoveryPending,configured_capacity:None,targets:0,available:0,requested_capacity:2,queued:false,error:Some("generated pending recovery".into())});
        assert!(!automatic_restart_safe(&response(status,vec![])));
    }
    #[test]
    fn plugin_policy_changes_use_the_existing_owner_rpc_without_another_installation() {
        for enabled in [true,false] {
            let (mut manager,send,jobs,_stop)=fixture();send.send(state(true,Sharing::default())).unwrap();manager.poll();
            let before=uu_core::plugins::PluginPreferences{enabled:true,..Default::default()};
            let after=uu_core::plugins::PluginPreferences{enabled,options:serde_json::from_value(serde_json::json!({"generated_option":true})).unwrap()};
            manager.loaded_plugins=if enabled{vec![generated_plugin()]}else{vec![]};
            manager.apply_plugin_snapshot(PluginSnapshot{directory:"generated".into(),plugins:vec![uu_core::service_admin::PluginInfo{id:"fixture".into(),name:"Generated extension".into(),version:"1".into(),enabled:true,compatible:true,error:String::new(),preferences:before.clone()}]});
            let mut preferences=uu_core::plugins::Preferences::default();preferences.plugins.insert("fixture".into(),after.clone());
            let candidate = update_package();
            let image = BuildVersion {
                revision: candidate.revision.clone(),
                build: candidate.build.clone(),
                ..Default::default()
            };
            manager.build = Some(BuildStatus {
                state: SERVICE_RUNNING, process_id: 42, installed: Some(image.clone()),
                running: Some(image), running_error: None, profile: None,
            });
            let mut entry=Entry{manager:Some(manager),plugin_preferences:Some(preferences),automatic_sync_enabled:true,..Default::default()};
            entry.schedule_automatic_sync_for(Some(&candidate));assert!(entry.deployment.is_none());
            assert!(matches!(jobs.try_recv(),Ok(Job::Rpc(Request::Plugins{request:PluginRequest::Save{id,expected,value}})) if id=="fixture"&&expected==before&&value==after));
        }
    }

    #[test]
    fn independent_profiles_never_schedule_service_updates_or_plugin_changes() {
        let (mut manager, send, jobs, _stop) = fixture();
        send.send(state(true, Sharing::default())).unwrap();
        manager.poll();
        manager.build = Some(BuildStatus { state:SERVICE_RUNNING, process_id:42,
            installed:Some(BuildVersion { revision:"a".repeat(40), service_version:Some("0.25.7".into()), source_committed_at:Some("2000-01-01T00:00:00+00:00".into()), built_at_utc:Some("2000-01-01T00:00:00+00:00".into()), ..Default::default() }), running:None, running_error:None, profile:None });
        let mut entry = Entry { manager:Some(manager), ..Default::default() };
        entry.set_loaded_plugins(vec![generated_plugin()], Some(Default::default()), false);
        entry.schedule_automatic_sync_for(Some(&update_package()));
        assert!(entry.deployment.is_none());
        assert!(!matches!(jobs.try_recv(), Ok(Job::Rpc(Request::Plugins { .. }))));
        entry.set_loaded_plugins(vec![], None, true);
        entry.schedule_automatic_sync_for(Some(&update_package()));
        assert!(matches!(entry.deployment, Some(Deployment::Install)));
    }

    fn update_package() -> uu_core::service_admin::deployment::Package {
        uu_core::service_admin::deployment::Package {
            revision: env!("UU_BUILD_COMMIT").into(),
            client_version: Some("0.25.9-rc1".into()),
            service_version: Some("0.25.9-rc1".into()),
            source_committed_at: Some("2099-01-01T00:00:00+00:00".into()),
            build: "f".repeat(64),
            built_at_utc: Some("2099-01-01T00:00:00+00:00".into()),
        }
    }
    #[test]
    fn service_card_and_update_target_use_service_versions_even_for_a_different_client() {
        let running = BuildVersion { revision: "a".repeat(40), service_version:Some("0.25.7".into()), ..Default::default() };
        let installed = BuildVersion { revision: "b".repeat(40), service_version:Some("0.25.8".into()), ..Default::default() };
        let mut build = BuildStatus { state: SERVICE_RUNNING, process_id: 42,
            installed: Some(installed), running: Some(running), running_error: None, profile: None };
        let mut package = update_package();
        package.client_version = Some("0.26.0".into());
        assert_eq!(service_card_label(&build).as_deref(), Some("v0.25.7"));
        assert_eq!(version_transition(&build, &package).as_deref(), Some("后台服务 v0.25.7 → v0.25.9-rc1"));
        build.running.as_mut().unwrap().service_version = None;
        assert_eq!(service_card_label(&build).as_deref(), Some("构建 aaaaaaaaaaaa"));
        assert!(version_transition(&build, &package).is_none());
        build.running = None;
        assert_eq!(service_card_label(&build).as_deref(), Some("已安装 v0.25.8"));
        build.process_id = 0;
        assert_eq!(service_card_label(&build).as_deref(), Some("v0.25.8"));
        assert_eq!(version_transition(&build, &package).as_deref(), Some("后台服务 v0.25.8 → v0.25.9-rc1"));
        package.service_version = Some("0.25.8".into());
        assert!(version_transition(&build, &package).is_none());
        build.installed = None;
        assert!(service_card_label(&build).is_none());
    }

    #[test]
    fn automatic_update_keeps_newer_services_and_stops_after_a_superseded_candidate() {
        let (mut manager, send, _jobs, _stop)=fixture();
        send.send(state(true, Sharing::default())).unwrap(); manager.poll();
        manager.build=Some(BuildStatus { state:SERVICE_RUNNING, process_id:42,
            installed:Some(BuildVersion { revision:"a".repeat(40), service_version:Some("0.25.7".into()), source_committed_at:Some("2099-02-01T00:00:00+00:00".into()), built_at_utc:Some("2099-02-01T00:00:00+00:00".into()), ..Default::default() }),
            running:None,running_error:None,profile:None });
        let mut entry=Entry { manager:Some(manager),automatic_sync_enabled:true,..Default::default() };
        let package=update_package();
        entry.schedule_automatic_sync_for(Some(&package)); assert!(entry.deployment.is_none());
        let installed=entry.manager.as_mut().unwrap().build.as_mut().unwrap().installed.as_mut().unwrap();
        installed.source_committed_at=None;
        installed.built_at_utc=None;
        entry.schedule_automatic_sync_for(Some(&package));
        assert!(entry.deployment.is_none(), "missing time cannot be fixed by elevation");
        let installed=entry.manager.as_mut().unwrap().build.as_mut().unwrap().installed.as_mut().unwrap();
        installed.service_version=None;
        installed.manifest=uu_core::service_admin::deployment::ManifestState::AccessDenied;
        entry.schedule_automatic_sync_for(Some(&package)); assert!(matches!(entry.deployment.take(),Some(Deployment::Install)));
        // The ordinary frontend cannot read protected package metadata. One
        // candidate is allowed, but the elevated policy rejects unknown order.
        assert_eq!(package.compare_service(&"a".repeat(40),None,None,None), uu_core::service_admin::deployment::ServiceOrder::Unknown);
        let (send, receive)=mpsc::channel(); entry.job=Some(receive);
        send.send(deployment::Event::Done(Ok(DeploymentOutcome::Superseded))).unwrap();
        entry.poll(&egui::Context::default(), &mut super::super::sharing_ui::HostUi::default());
        entry.schedule_automatic_sync_for(Some(&package));
        assert!(entry.job.is_none() && entry.deployment.is_none());
        assert!(entry.feedback.text().contains("已保留正在使用的服务版本"));
        entry.automatic_update_attempted=false;
        let installed=entry.manager.as_mut().unwrap().build.as_mut().unwrap().installed.as_mut().unwrap();
        installed.manifest=uu_core::service_admin::deployment::ManifestState::Verified;
        installed.service_version=Some("0.25.7".into());
        installed.source_committed_at=Some("2000-01-01T00:00:00+00:00".into());
        installed.built_at_utc=Some("2000-01-01T00:00:00+00:00".into());
        entry.schedule_automatic_sync_for(Some(&package)); assert!(matches!(entry.deployment,Some(Deployment::Install)));
    }
    #[test]
    fn update_ownership_blocks_duplicate_actions_and_completion_retires_progress() {
        let (manager, _send, jobs, _stop)=fixture();
        let (send, receive)=mpsc::channel();
        let mut entry=Entry { manager:Some(manager),job:Some(receive),automatic_update_attempted:true,..Default::default() };
        entry.toggle(); assert!(entry.deployment.is_none()); assert!(jobs.try_recv().is_err());
        let ctx=egui::Context::default(); let mut host=super::super::sharing_ui::HostUi::default();
        send.send(deployment::Event::Stage(deployment::Stage::Waiting)).unwrap();
        entry.poll(&ctx,&mut host);
        assert!(entry.job.is_some()); assert_eq!(entry.deployment_stage,deployment::Stage::Waiting);
        send.send(deployment::Event::Done(Ok(DeploymentOutcome::WaitingForInstallation))).unwrap();
        entry.poll(&ctx,&mut host);
        assert!(entry.job.is_none()); assert!(entry.automatic_update_attempted);
        assert!(entry.feedback.text().contains("另一个服务更新"));
        assert!(matches!(jobs.try_recv(),Ok(Job::Refresh)));
    }

}

//! Save both roles first, then apply the host entrance only at a reserved idle point.
use super::received;
use eframe::egui;
#[cfg(windows)]
use std::time::Instant;
use std::{sync::mpsc, time::Duration};
#[cfg(not(windows))]
use uu_core::device_book::Store;
use uu_core::{
    device_book::Service,
    internet::enrollment::{Enrollment, Publication},
    Config,
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activation {
    Applied,
    Deferred,
}
pub(super) struct Joined {
    service: Service,
    activation: Activation,
    #[cfg(windows)]
    intent: Option<String>,
}
#[cfg(windows)]
const WAITING: &str = "已加入连接服务。保持应用运行，空闲后自动启用；关闭后下次打开继续。";
#[cfg(not(windows))]
const WAITING: &str = "已加入连接服务。保持应用运行，空闲后自动启用本机共享。";
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Apply {
    Applied,
    Deferred,
    Superseded,
}
#[cfg(any(windows, test))]
fn activation_state(actual: &str, restart_required: bool, intended: &str) -> Apply {
    if !restart_required {
        Apply::Applied
    } else if actual == intended {
        Apply::Deferred
    } else {
        Apply::Superseded
    }
}
#[derive(Default)]
pub(crate) struct Join {
    open: bool,
    account_mode: bool,
    account: super::account::Account,
    code: Zeroizing<String>,
    insecure_skip_verify: bool,
    error: String,
    notice: String,
    pending: Option<mpsc::Receiver<Result<Joined, String>>>,
    #[cfg(windows)]
    retry: Option<mpsc::Receiver<(String, Result<Apply, String>)>>,
    #[cfg(windows)]
    config: Option<Config>,
    #[cfg(windows)]
    restore: Option<mpsc::Receiver<Result<Option<String>, String>>>,
    #[cfg(windows)]
    intent: Option<String>,
    deferred: bool,
    #[cfg(windows)]
    next_retry: Option<Instant>,
    changed: bool,
}
impl Join {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }
    #[cfg(windows)]
    pub(crate) fn bind_config(&mut self, config: Option<&Config>, ctx: &egui::Context) {
        if self.config.is_some() {
            return;
        }
        let Some(config) = config.cloned() else {
            return;
        };
        self.config = Some(config.clone());
        let context = ctx.clone();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(super::pending::load(&config).map_err(|error| format!("{error:#}")));
            context.request_repaint();
        });
        self.restore = Some(receive);
    }
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.account_mode = false;
        self.insecure_skip_verify = false;
        self.account = Default::default();
        self.error.clear();
    }
    pub(super) fn open_account(&mut self, config: Option<&Config>, address: &str) {
        self.open();
        self.account_mode = true;
        match super::account::Account::for_service(config, address) {
            Ok(account) => self.account = account,
            Err(error) => {
                self.error = format!("{error:#}");
                self.open = false;
            }
        }
    }
    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        if let Some(result) = received(&self.restore).map(|result| result.and_then(|result| result))
        {
            self.restore = None;
            match result {
                Ok(Some(revision)) if self.intent.is_none() => {
                    self.intent = Some(revision);
                    self.deferred = true;
                    self.notice = uu_i18n::text(WAITING).into();
                }
                Ok(_) => {}
                Err(error) => {
                    self.error = format!(
                        "{}：{error}",
                        uu_i18n::text("未能读取待启用状态，请在服务管理中确认配置")
                    )
                }
            }
        }
        if let Some(result) = received(&self.pending).map(|result| result.and_then(|result| result))
        {
            self.pending = None;
            match result {
                Ok(joined) => {
                    let _ = joined.service;
                    self.open = false;
                    self.code.clear();
                    self.account = Default::default();
                    self.error.clear();
                    self.changed = true;
                    self.deferred = joined.activation == Activation::Deferred;
                    #[cfg(windows)]
                    {
                        self.intent = joined.intent;
                        self.next_retry = None;
                    }
                    self.notice = uu_i18n::text(if self.deferred {
                        WAITING
                    } else {
                        "已加入连接服务，本机共享已启用。"
                    })
                    .into();
                }
                Err(error) => self.error = error,
            }
        }
        #[cfg(windows)]
        {
            if let Some(result) = received(&self.retry) {
                self.retry = None;
                match result {
                    Ok((revision, result)) if self.intent.as_deref() == Some(&revision) => {
                        match result {
                            Ok(Apply::Applied) => {
                                self.deferred = false;
                                self.intent = None;
                                self.error.clear();
                                self.notice = uu_i18n::text("本机连接服务已启用。").into();
                            }
                            Ok(Apply::Superseded) => {
                                self.deferred = false;
                                self.intent = None;
                                self.notice = uu_i18n::text(
                                    "服务配置已再次修改，请在服务管理中保存并重启服务。",
                                )
                                .into();
                            }
                            Ok(Apply::Deferred) => {}
                            Err(error) => self.error = error,
                        }
                    }
                    Ok(_) => {}
                    Err(error) => self.error = error,
                }
                self.next_retry = Some(Instant::now() + Duration::from_secs(5));
            }
            if self.deferred
                && self.retry.is_none()
                && self.next_retry.is_none_or(|at| Instant::now() >= at)
            {
                if let (Some(config), Some(revision)) = (self.config.clone(), self.intent.clone()) {
                    let context = ctx.clone();
                    let (send, receive) = mpsc::channel();
                    std::thread::spawn(move || {
                        let result = activate_background(&config, &revision);
                        let _ = send.send((revision, result));
                        context.request_repaint();
                    });
                    self.retry = Some(receive);
                }
            }
        }
        let busy = self.pending.is_some();
        #[cfg(windows)]
        let busy = busy || self.retry.is_some() || self.restore.is_some();
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if self.deferred {
            ctx.request_repaint_after(Duration::from_secs(5));
        }
    }
    pub(crate) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }
    #[cfg(not(windows))]
    pub(crate) fn activation_pending(&self) -> bool {
        self.deferred
    }
    #[cfg(not(windows))]
    pub(crate) fn require_activation(&mut self) {
        self.deferred = true;
        self.notice = uu_i18n::text(WAITING).into();
    }
    #[cfg(not(windows))]
    pub(crate) fn activation_started(&mut self) {
        self.deferred = false;
        self.notice = uu_i18n::text("已保存并请求启用本机共享，连接状态见下方。").into();
    }
    pub(crate) fn status(&self, ui: &mut egui::Ui) {
        if !self.notice.is_empty() {
            ui.weak(&self.notice);
        }
        if !self.error.is_empty() && !self.open {
            ui.colored_label(crate::theme::palette(ui.visuals()).danger, &self.error);
        }
    }
    pub(crate) fn show(&mut self, ctx: &egui::Context, config: Option<&Config>) {
        #[cfg(windows)]
        self.bind_config(config, ctx);
        self.poll(ctx);
        if !self.open {
            return;
        }
        let mut open = true;
        let title = if self.account_mode && self.account.managing() {
            "管理账号网络"
        } else {
            "添加服务器"
        };
        egui::Window::new(uu_i18n::text(title))
            .id("connection-service-enrollment".into())
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(if self.account_mode { 540. } else { 440. })
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add_enabled_ui(self.pending.is_none(), |ui| {
                    ui.horizontal(|ui| {
                        crate::theme::tab_value(
                            ui,
                            &mut self.account_mode,
                            false,
                            uu_i18n::text("接入码"),
                        );
                        if crate::theme::tab_value(
                            ui,
                            &mut self.account_mode,
                            true,
                            uu_i18n::text("账号网络"),
                        )
                        .clicked()
                        {
                            self.error.clear();
                        }
                    });
                });
                ui.separator();
                if self.account_mode {
                    if let Some(job) = self.account.show(ui, config, self.pending.is_some()) {
                        self.pending = Some(job);
                        self.error.clear();
                    }
                    if !self.error.is_empty() {
                        ui.colored_label(crate::theme::palette(ui.visuals()).danger, &self.error);
                    }
                    return;
                }
                ui.label(uu_i18n::text("粘贴管理员提供的接入码或链接"));
                if ui
                    .add_enabled(
                        self.pending.is_none(),
                        crate::theme::Input::new(&mut *self.code)
                            .password(true)
                            .char_limit(128 * 1024)
                            .desired_width(f32::INFINITY)
                            .hint_text("eclipse://connect/…"),
                    )
                    .changed()
                {
                    self.insecure_skip_verify = false;
                }
                ui.weak(uu_i18n::text(
                    "加入后可互相发现设备；优先直连，需要时自动中转。桌面访问仍需配对授权。",
                ));
                if !self.error.is_empty() {
                    ui.colored_label(crate::theme::palette(ui.visuals()).danger, &self.error);
                }
                ui.add_enabled_ui(self.pending.is_none(), |ui| {
                    super::certificate_choice(ui, &mut self.insecure_skip_verify)
                });
                let parsed = decode_for_join(&self.code, self.insecure_skip_verify);
                if let Ok(value) = &parsed {
                    ui.horizontal(|ui| {
                        ui.weak(uu_i18n::text("设备组"));
                        ui.label(&value.name);
                    });
                    ui.weak(super::display_name(&Default::default(), &value.url));
                }
                if self.pending.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(uu_i18n::text("正在加入连接服务…"));
                    });
                } else if ui
                    .add_enabled(
                        config.is_some() && !self.code.trim().is_empty(),
                        crate::theme::primary_button(uu_i18n::text("加入并启用")),
                    )
                    .clicked()
                {
                    match parsed {
                        Err(error) => self.error = uu_i18n::text(&error.to_string()).into(),
                        Ok(invitation) => {
                            let config = config.unwrap().clone();
                            let context = ctx.clone();
                            let (send, receive) = mpsc::channel();
                            std::thread::spawn(move || {
                                let _ = send.send(join(&config, &invitation));
                                context.request_repaint();
                            });
                            self.pending = Some(receive);
                            self.error.clear();
                            self.notice.clear();
                        }
                    }
                }
            });
        self.open = open && self.open;
        if !self.open {
            self.account = Default::default();
            self.code.clear();
        }
    }
}
/// An invitation describes the remote service. The local operator chooses
/// whether this particular installation verifies its certificate.
fn decode_for_join(code: &str, insecure_skip_verify: bool) -> anyhow::Result<Enrollment> {
    let mut invitation = Enrollment::decode(code)?;
    // A pasted invitation supplies the destination, never a new trust anchor.
    invitation.ca = None;
    invitation.insecure_skip_verify = insecure_skip_verify;
    Ok(invitation)
}
pub(super) fn join(config: &Config, invitation: &Enrollment) -> Result<Joined, String> {
    let directory = config.at("device-trust");
    #[cfg(windows)]
    {
        use uu_core::service_admin::{connections, Request, Response};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let response = runtime
            .block_on(uu_core::service_admin::windows::request_owner(
                Request::Connections {
                    request: connections::Request::Import {
                        invitation: invitation.encode().map_err(|e| e.to_string())?,
                    },
                },
            ))
            .map_err(|error| {
                format!(
                    "{}：{error:#}",
                    uu_i18n::text("未能保存本机服务配置，请在服务管理中启动或更新服务后重试")
                )
            })?;
        let snapshot = match response {
            Response::Connections { snapshot } => snapshot,
            Response::Error { message } => return Err(message),
            _ => return Err(uu_i18n::text("主机尚不支持接入码，请更新服务后重试。").into()),
        };
        let imported = snapshot
            .imported
            .ok_or_else(|| uu_i18n::text("主机没有确认导入结果，请刷新后重试。").to_owned())?;
        let service = uu_core::internet::enrollment::import(
            &directory,
            invitation,
            Publication::Mirror(&imported.device),
            true,
        )
        .map_err(|error| {
            format!(
                "{}：{error:#}",
                uu_i18n::text("本机服务配置已保存，但客户端配置保存失败；重新加入即可补齐")
            )
        })?;
        let activation = if snapshot.restart_required {
            Activation::Deferred
        } else {
            Activation::Applied
        };
        let intent = if activation == Activation::Deferred {
            super::pending::save(config, &snapshot.revision).map_err(|error| format!("{}：{error:#}",
                uu_i18n::text("连接服务已保存，但待启用状态保存失败；请保持应用运行并重新加入，或在服务管理中重启服务")))?;
            Some(snapshot.revision)
        } else {
            None
        };
        Ok(Joined {
            service,
            activation,
            intent,
        })
    }
    #[cfg(not(windows))]
    {
        let trust =
            uu_core::device_trust::TrustStore::open(&directory).map_err(|e| e.to_string())?;
        let book = Store::open(&directory)
            .and_then(|store| store.read())
            .map_err(|e| e.to_string())?;
        let name = book.sharing.name;
        let device = trust.card(&name).id();
        let service = uu_core::internet::enrollment::import(
            &directory,
            invitation,
            Publication::PreserveOrDefault(&device),
            true,
        )
        .map_err(|e| format!("{e:#}"))?;
        let changed = !book.services.iter().any(|old| old == &service);
        Ok(Joined {
            service,
            activation: if changed {
                Activation::Deferred
            } else {
                Activation::Applied
            },
        })
    }
}

#[cfg(windows)]
fn activate_background(config: &Config, revision: &str) -> Result<Apply, String> {
    use uu_core::service_admin::{
        windows::{control_owner, request_owner},
        Request, Response,
    };
    let apply = || -> anyhow::Result<Apply> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let inspect = || -> anyhow::Result<Apply> {
            match runtime.block_on(request_owner(Request::Connections {
                request: uu_core::service_admin::connections::Request::Inspect,
            }))? {
                Response::Connections { snapshot } => Ok(activation_state(
                    &snapshot.revision,
                    snapshot.restart_required,
                    revision,
                )),
                Response::Error { message } => anyhow::bail!("{message}"),
                _ => anyhow::bail!("unexpected connections inspection response"),
            }
        };
        let state = inspect()?;
        if state != Apply::Deferred {
            return Ok(state);
        }
        if !crate::service_ui::enrollment_restart_ready()? {
            return Ok(Apply::Deferred);
        }
        let token = uuid::Uuid::new_v4().to_string();
        if !matches!(
            runtime.block_on(request_owner(Request::ConfigurationSwitch {
                token: token.clone(),
                release: false
            }))?,
            Response::Applied
        ) {
            return Ok(Apply::Deferred);
        }
        let result = (|| {
            let state = inspect()?;
            if state != Apply::Deferred {
                return Ok(state);
            }
            if !crate::service_ui::enrollment_restart_ready()? {
                return Ok(Apply::Deferred);
            }
            control_owner(false)?;
            control_owner(true)?;
            // SCM running is not the media worker's configuration receipt.
            // The next Inspect must confirm it before clearing the intention.
            Ok(Apply::Deferred)
        })();
        let _ = runtime.block_on(request_owner(Request::ConfigurationSwitch {
            token,
            release: true,
        }));
        result
    };
    let result = apply().and_then(|state| {
        if state != Apply::Deferred {
            super::pending::clear(config, revision)?;
        }
        Ok(state)
    });
    result.map_err(|error| {
        format!(
            "{}：{error:#}",
            uu_i18n::text("服务配置已保存，自动启用暂未完成；请在服务管理中检查")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_activation_requires_its_saved_revision_and_accepts_already_applied_newer_config() {
        assert_eq!(activation_state("first", true, "first"), Apply::Deferred);
        assert_eq!(activation_state("second", true, "first"), Apply::Superseded);
        assert_eq!(activation_state("second", false, "first"), Apply::Applied);
        assert_eq!(activation_state("first", false, "first"), Apply::Applied);
    }
    #[test]
    fn lost_enrollment_worker_exposes_unknown_result_without_losing_the_pasted_code() {
        let (send, receive) = mpsc::channel();
        let mut join = Join {
            open: true,
            code: Zeroizing::new("owned fixture".into()),
            pending: Some(receive),
            ..Default::default()
        };
        drop(send);
        join.poll(&egui::Context::default());
        assert!(join.pending.is_none() && !join.error.is_empty());
        assert_eq!(join.code.as_str(), "owned fixture");
        assert!(join.open && !join.deferred);
    }
    #[test]
    fn account_enrollment_mirrors_the_gui_device_into_separate_host_storage() {
        use uu_core::{
            device_book::Store,
            device_trust::TrustStore,
            service_admin::connections::{execute, Request},
        };
        let root =
            std::env::temp_dir().join(format!("eclipse-account-mirror-{}", uuid::Uuid::new_v4()));
        let client = root.join("desktop");
        let host = root.join("host");
        let client_id = TrustStore::open(&client).unwrap().card("Desktop").id();
        let host_id = TrustStore::open(&host).unwrap().card("Host").id();
        assert_ne!(client_id, host_id);
        let ca =
            include_str!("../../../../vendor/webrtc-dtls/examples/certificates/server.pub.pem");
        let invitation = Enrollment {
            version: 2,
            name: "desktop@example.test".into(),
            url: format!("wss://signal.example.invalid/v1/signal?account={client_id}"),
            token: Zeroizing::new("ab".repeat(32)),
            ca: Some(ca.into()),
            insecure_skip_verify: true,
        };
        let request = Request::Import {
            invitation: invitation.encode().unwrap(),
        };
        let transmitted = serde_json::to_vec(&request).unwrap();
        let snapshot = execute(&host, &[], serde_json::from_slice(&transmitted).unwrap()).unwrap();
        assert!(snapshot.restart_required);
        assert!(!serde_json::to_string(&snapshot)
            .unwrap()
            .contains(invitation.token.as_str()));
        let imported = snapshot.imported.unwrap();
        assert_eq!(imported.device, client_id);
        let mirrored = uu_core::internet::enrollment::import(
            &client,
            &invitation,
            Publication::Mirror(&imported.device),
            true,
        )
        .unwrap();
        let saved = Store::open(&host)
            .unwrap()
            .read()
            .unwrap()
            .services
            .pop()
            .unwrap();
        assert_eq!(mirrored.published_name, saved.published_name);
        assert_eq!(mirrored.address, saved.address);
        assert!(mirrored.insecure_skip_verify && saved.insecure_skip_verify);
        assert_ne!(mirrored.token_file, saved.token_file);
        assert_eq!(
            std::fs::read(&mirrored.token_file).unwrap(),
            std::fs::read(&saved.token_file).unwrap()
        );
        assert_ne!(mirrored.certificate, saved.certificate);
        for path in [mirrored.certificate.unwrap(), saved.certificate.unwrap()] {
            assert_eq!(std::fs::read_to_string(path).unwrap().trim(), ca.trim());
        }
        assert_eq!(TrustStore::open(&host).unwrap().card("Host").id(), host_id);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn pasted_invitation_cannot_choose_certificate_policy_for_the_recipient() {
        let mut invitation = Enrollment::new(
            "Owned".into(),
            uu_core::internet::enrollment::group_url("wss://example.test", &uuid::Uuid::new_v4())
                .unwrap(),
            Zeroizing::new("ab".repeat(32)),
            Some(
                include_str!("../../../../vendor/webrtc-dtls/examples/certificates/server.pub.pem")
                    .into(),
            ),
        )
        .unwrap();
        invitation.insecure_skip_verify = true;
        let code = invitation.encode().unwrap();
        let strict = decode_for_join(&code, false).unwrap();
        assert!(!strict.insecure_skip_verify && strict.ca.is_none());
        invitation.insecure_skip_verify = false;
        let skipped = decode_for_join(&invitation.encode().unwrap(), true).unwrap();
        assert!(skipped.insecure_skip_verify && skipped.ca.is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn local_enrollment_publishes_the_saved_identity_and_reimport_does_not_request_restart() {
        let root =
            std::env::temp_dir().join(format!("eclipse-enrollment-ui-{}", uuid::Uuid::new_v4()));
        let config = Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: String::new(),
        };
        let invitation = Enrollment::new(
            "Fixture service".into(),
            uu_core::internet::enrollment::group_url(
                "wss://signal.example/v1/signal",
                &uuid::Uuid::new_v4(),
            )
            .unwrap(),
            Zeroizing::new("ab".repeat(32)),
            None,
        )
        .unwrap();
        let first = super::join(&config, &invitation).unwrap();
        assert!(first.activation == Activation::Deferred && first.service.host_enabled);
        let second = super::join(&config, &invitation).unwrap();
        assert!(second.activation == Activation::Applied);
        assert_eq!(first.service.id, second.service.id);
        let identity = uu_core::device_trust::TrustStore::open(config.at("device-trust"))
            .unwrap()
            .card("Fixture host")
            .id();
        assert_eq!(second.service.published_name, identity);
        let mut restored = invitation.clone();
        restored.insecure_skip_verify = true;
        let changed = super::join(&config, &restored).unwrap();
        assert!(changed.service.insecure_skip_verify && changed.activation == Activation::Deferred);
        assert_eq!(changed.service.id, first.service.id);
        let strict_again = super::join(&config, &invitation).unwrap();
        assert_eq!(strict_again.service.id, first.service.id);
        assert!(
            !strict_again.service.insecure_skip_verify
                && strict_again.activation == Activation::Deferred
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

//! Explicit local management and per-stream temporary display controls.
#[path = "virtual_display_preparation.rs"]
mod preparation_ui;
#[cfg(windows)]
pub(super) use preparation_ui::active as preparation_active;
use eframe::egui;
use crate::ui_feedback::{Feedback, Kind, Scope};
use std::{
    collections::{BTreeMap,BTreeSet},
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LocalOwner {
    Foreground,
    Background,
}
impl LocalOwner {
    fn label(self) -> &'static str {
        match self {
            Self::Foreground => uu_i18n::text("前台 · 当前 Eclipse 进程"),
            Self::Background => uu_i18n::text(if cfg!(windows) { "后台 · Windows 服务" } else { "后台" }),
        }
    }
    fn lifetime(self) -> &'static str {
        match self {
            Self::Foreground => uu_i18n::text(if cfg!(windows) {
                "临时屏随当前进程退出清理；持久屏在程序退出后仍保持启用，下次启动会接管原设备。"
            } else {
                "临时屏随当前进程退出清理；持久屏的配置和布局会保留，下次启动时恢复。"
            }),
            Self::Background => uu_i18n::text(
                "由后台服务管理；持久屏在服务停止或更新时仍保持启用，手动禁用或删除才会断开。",
            ),
        }
    }
}

#[derive(Debug)]
struct LocalFailure {
    message: String,
    submitted_unknown: bool,
    retained_lease: Option<uu_core::virtual_display::LeaseId>,
    preparation: Option<uu_core::virtual_display::preparation::Status>,
    details: String,
}
fn local_error(error: &anyhow::Error) -> LocalFailure {
    use uu_core::virtual_display::Error;
    let message = match error.downcast_ref::<Error>() {
        Some(Error::Preparation(status)) => {
            uu_core::native_virtual_display::preparation_message(status)
        }
        Some(Error::CleanupPending { .. }) => {
            uu_i18n::text("虚拟副屏尚未完成清理，请保留本次操作并查看诊断详情。").into()
        }
        Some(Error::Platform(_)) | None => {
            uu_i18n::text("虚拟副屏操作未完成，请检查后台状态或查看诊断详情。").into()
        }
        _ => uu_core::native_virtual_display::error_message(error),
    };
    let retained_lease = match error.downcast_ref::<uu_core::virtual_display::Error>() {
        Some(uu_core::virtual_display::Error::CleanupPending { id, .. }) => Some(*id),
        _ => None,
    };
    let preparation = match error.downcast_ref::<Error>() {
        Some(Error::Preparation(status)) => Some(status.clone()),
        _ => None,
    };
    LocalFailure {
        message,
        retained_lease,
        preparation,
        details: format!("{error:#}"),
        submitted_unknown: error
            .downcast_ref::<uu_core::service_admin::SubmittedUnknown>()
            .is_some(),
    }
}

fn administrator_required(owner: LocalOwner) -> bool {
    #[cfg(windows)]
    {let _=owner;return false;}
    #[cfg(not(windows))]
    {
        let _ = owner;
        false
    }
}
use uu_core::{
    native_virtual_display::{Client, LocalRequest, Request, Response},
    virtual_display::{Display, Owner, Slot, Spec, Status},
};

fn driver_check_feedback(status:&Status)->(Kind,String) {
    use uu_core::virtual_display::preparation::Phase;
    if cfg!(windows) && driver_missing(status) {
        return (Kind::Info, uu_i18n::text("驱动检测完成：未安装所需驱动，可选择安装驱动。").into());
    }
    if let Some(preparation)=&status.preparation {
        if preparation.phase!=Phase::Ready || preparation.error.is_some() {
            let kind=if preparation.error.is_some() || matches!(preparation.phase,Phase::Failed|Phase::RecoveryPending|Phase::Unsupported) {Kind::Error}
                else if preparation_ui::active(preparation){Kind::Progress}else{Kind::Info};
            return (kind,uu_i18n::format!("驱动检查结果：{}",uu_core::native_virtual_display::preparation_message(preparation)));
        }
    }
    if !cfg!(windows) {
        return if status.supported && status.driver_present {
            (Kind::Success, uu_i18n::text("检测完成：可以创建 Linux 虚拟显示器。").into())
        } else {
            (Kind::Error, uu_i18n::text("检测完成：当前环境不支持虚拟显示器。").into())
        };
    }
    if status.supported && status.driver_present {
        (Kind::Success,uu_i18n::text("驱动检查完成：驱动已就绪，可启用虚拟显示器。").into())
    }else{
        (Kind::Error,uu_i18n::text(if status.supported {"驱动检查完成：尚未检测到可用驱动，请完成驱动准备。"}else{"驱动检查完成：当前系统不支持虚拟显示器。"}).into())
    }
}
fn driver_missing(status: &Status) -> bool {
    use uu_core::virtual_display::preparation::Phase;
    status.supported && !status.driver_present && status.preparation.as_ref().is_none_or(|s|
        matches!(s.phase, Phase::NeedsDriver | Phase::NeedsElevation))
}
fn driver_ready(status: &Status) -> bool {
    status.supported && status.driver_present && status.preparation.as_ref().is_none_or(|s|
        s.phase == uu_core::virtual_display::preparation::Phase::Ready && s.error.is_none())
}

#[derive(Clone, Copy)]
enum Startup {
    Waiting(Instant),
    Finished,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingReplace {
    Replace,
    Restore(uu_core::virtual_display::LeaseId),
}
#[derive(Clone,PartialEq,Eq)]
struct DisplayEditor { id:uu_core::virtual_display::LeaseId, name:String, spec:Spec }
impl From<&Display> for DisplayEditor {
    fn from(display:&Display)->Self {Self{id:display.id,name:display.name.clone(),spec:display.spec}}
}

impl DisplayEditor {
    fn properties(&mut self, ui: &mut egui::Ui, wide: bool) {
        let mut name = |ui: &mut egui::Ui| {
            ui.label(uu_i18n::text("名称"));
            let width = if wide { 148. } else { ui.available_width() };
            ui.add(crate::theme::Input::new(&mut self.name).desired_width(width).char_limit(64))
                .on_hover_text(uu_i18n::text(if cfg!(windows) {
                    "名称同步到 Windows 设备属性；显示设置中的名称在下次启用时更新。"
                } else {
                    "名称仅保存到此虚拟显示器配置；Sway 输出名仍为 HEADLESS 编号。"
                }));
        };
        if wide {
            name(ui);
            crate::virtual_display_presets::display_spec_row(ui, &mut self.spec);
        } else {
            ui.horizontal(name);
            crate::virtual_display_presets::spec_editor(ui, &mut self.spec);
        }
    }
}

fn different_local_spec(
    original: Spec,
    local: uu_core::client_settings::LocalDisplay,
) -> Result<Spec, &'static str> {
    let spec = crate::virtual_display_presets::matching_local_spec(local, original)
        .ok_or("无法取得受支持的本地显示器分辨率和刷新率。")?;
    if spec == original { Err("此虚拟屏的规格已匹配本地屏幕。") } else { Ok(spec) }
}

/// The hint keeps an open manager cheap to draw. Only the fresh measurement
/// at the actual click can become a Configure request.
fn match_local_screen(
    ui: &mut egui::Ui,
    original: &DisplayEditor,
    hint: uu_core::client_settings::LocalDisplay,
    dirty: bool,
    can_save: bool,
) -> Result<Option<DisplayEditor>, &'static str> {
    let reason = if dirty {
        Some("请先保存或还原此虚拟屏的未保存修改。")
    } else if !can_save {
        Some("当前无法更改此虚拟屏，请检查管理权限和操作状态。")
    } else {
        different_local_spec(original.spec, hint).err()
    };
    let response = ui.add_enabled(
        reason.is_none(), crate::theme::secondary_button(uu_i18n::text("匹配本地屏幕")),
    );
    if let Some(message) = reason {
        response.on_disabled_hover_text(uu_i18n::text(message));
        return Ok(None);
    }
    if response.on_hover_text(uu_i18n::text("使用当前窗口所在显示器的分辨率和刷新率，保留此虚拟屏的名称与 HDR。")).clicked() {
        let current = crate::window::virtual_display_local_mode(ui.ctx(), ui.ctx().viewport_id());
        let spec = different_local_spec(original.spec, current)?;
        Ok(Some(DisplayEditor { spec, ..original.clone() }))
    } else {
        Ok(None)
    }
}

#[derive(Default)]
pub struct State {
    pub open: bool,
    local_owner: Option<LocalOwner>,
    local_initial_refresh: bool,
    local_selector: bool,
    foreground_displays: BTreeSet<uu_core::virtual_display::LeaseId>,
    spec: Spec,
    persistent_new:Option<bool>,
    status: Option<Status>,
    displays: Vec<Display>,
    editors: BTreeMap<uu_core::virtual_display::LeaseId,DisplayEditor>,
    submitted_editor: Option<uu_core::virtual_display::LeaseId>,
    limit_draft: Option<u16>,
    next_inventory_check: Option<Instant>,
    slots: Vec<Slot>,
    worker: Option<mpsc::Receiver<Result<Response, LocalFailure>>>,
    worker_owner: Option<LocalOwner>,
    worker_started: Option<Instant>,
    worker_timed_out: bool,
    worker_preparation: bool,
    driver_check_pending: bool,
    driver_install_prompt: bool,
    reinstall_confirmation: bool,
    driver_reinstalling: bool,
    enable_after_install: Option<uu_core::virtual_display::LeaseId>,
    inspect_inflight: bool,
    deferred_request: Option<LocalRequest>,
    uncertain_owners: BTreeSet<LocalOwner>,
    pending: Option<(u64, Instant)>,
    pending_timed_out: bool,
    pending_replace: Option<PendingReplace>,
    swap_begin: Option<(String, bool)>,
    swap_target_source: Option<String>,
    swap_failed: bool,
    last_synced_snapshot: Option<Instant>,
    pub source: Option<(String, Instant)>,
    source_timed_out: bool,
    notice: String,
    notice_changed: bool,
    feedback: Feedback,
    forwarded_notice: String,
    details_open_requested: bool,
    details: String,
    preparation: Option<uu_core::virtual_display::preparation::Status>,
    background_setup_requested: bool,
    next_preparation_check: Option<Instant>,
    remote_inventory_uncertain: bool,
    remote_refresh_requested: bool,
    remote_refresh_attempted: bool,
    startup: Option<Startup>,
    initial_timed_out: bool,
    remote_create_supported: bool,
    fixed_source: Option<String>,
    create_requested: bool,
}
impl State {
    #[cfg(test)]
    pub(super) fn generated_preview()->Self {
        let displays=[("Athena Luna",true,Spec::default()),("Apollo Sirius",false,Spec{width:2560,height:1440,refresh_millihz:120_000,hdr:true})]
            .into_iter().enumerate().map(|(index,(name,persistent,spec))|Display {
                id:uu_core::virtual_display::LeaseId(uuid::Uuid::from_u128(index as u128+1)),owner:Owner::Manual,
                spec,actual:(index!=0).then_some(spec),name:name.into(),source:format!("generated-source-{index}"),active:index!=0,detached:false,persistent,enabled:index!=0,restore_layout:true,cleanup_pending:false,last_error:None,replaced_display:None,
            }).collect();
        let mut state=Self{local_owner:Some(LocalOwner::Background),..Default::default()};
        state.receive(Response::Snapshot {
            status:Status{supported:true,driver_present:true,available_slots:14,leased:1,allocated:1,keep_after_stream:false,limit:16,supports_lifetimes:true,supports_configuration:true,supports_catalog:true,on_demand:false,supports_replace:false,explanation:String::new(),install_url:String::new(),preparation:None},
            displays,slots:Vec::new(),
        },Some(LocalOwner::Background));
        state
    }
    #[cfg(test)]
    pub(super) fn show_generated_preview(&mut self,ui:&mut egui::Ui) {
        // The isolated visual probe never polls or calls a real service.
        self.contents(ui,&ui.ctx().clone(),None,true);
    }
    pub(super) fn new_is_persistent(&self)->bool {self.persistent_new.unwrap_or(false)}
    pub(super) fn spec(&self) -> Spec {
        self.spec
    }
    pub(super) fn prepare_startup(&mut self, spec: Spec) {
        self.prepare_startup_with_lifetime(spec,false);
    }
    pub(super) fn prepare_startup_with_lifetime(&mut self, spec: Spec, persistent:bool) {
        self.spec = spec;
        self.startup = Some(Startup::Waiting(Instant::now()));
        self.initial_timed_out = false;
        self.message(Kind::Progress, uu_i18n::text(if persistent {"正在创建持久虚拟显示器…"}else{"正在创建临时虚拟副屏…"}).into());
    }
    fn poll_startup(&mut self) {
        let Some(Startup::Waiting(started)) = self.startup else {
            return;
        };
        if !self.initial_timed_out
            && started.elapsed() > uu_core::native_virtual_display::OPERATION_TIMEOUT
        {
            self.initial_timed_out = true;
            self.message(Kind::Progress, uu_i18n::text("虚拟副屏操作尚未确认，正在等待回执；确认前不能再次操作，断开连接仍会清理临时屏").into());
        }
    }
    pub(super) fn startup_failed(&mut self, message: String) {
        self.startup = Some(Startup::Finished);
        self.message(Kind::Error, message);
    }
    fn take_create_request(&mut self) -> bool {
        std::mem::take(&mut self.create_requested)
    }
    fn request_background_setup(&mut self) {
        if self.busy() {
            return;
        }
        self.background_setup_requested = true;
        self.open = false;
    }
    fn take_background_setup_request(&mut self) -> bool {
        std::mem::take(&mut self.background_setup_requested)
    }
    fn take_remote_refresh_request(&mut self) -> bool {
        if self.busy() || !self.remote_inventory_uncertain || !self.remote_refresh_requested {
            return false;
        }
        self.remote_refresh_requested = false;
        self.remote_refresh_attempted = true;
        true
    }
    fn preparation_refresh_due(&self, now: Instant) -> bool {
        self.open
            && !self.busy()
            && !self.local_mutations_blocked()
            && self
                .preparation
                .as_ref()
                .is_some_and(|s| s.queued && preparation_ui::active(s))
            && self.next_preparation_check.is_some_and(|at| now >= at)
    }
    pub fn reset_remote(&mut self) {
        self.open = false;
        self.local_owner = None;
        self.local_selector = false;
        self.local_initial_refresh = false;
        self.pending = None;
        self.deferred_request = None;
        self.pending_timed_out = false;
        self.pending_replace = None;
        self.swap_begin = None;
        self.swap_target_source = None;
        self.swap_failed = false;
        self.last_synced_snapshot = None;
        self.source = None;
        self.source_timed_out = false;
        self.status = None;
        self.displays.clear();
        self.editors.clear();self.submitted_editor=None;self.limit_draft=None;self.next_inventory_check=None;
        self.slots.clear();
        self.preparation = None;
        self.driver_check_pending=false;
        self.driver_install_prompt=false;
        self.enable_after_install=None;
        self.details.clear();
        self.background_setup_requested = false;
        self.next_preparation_check = None;
        self.remote_inventory_uncertain = false;
        self.remote_refresh_requested = false;
        self.remote_refresh_attempted = false;
        self.notice.clear();
        self.feedback.clear_scope(&Scope::VirtualDisplays);
        self.forwarded_notice.clear();
        self.notice_changed = false;
        self.startup = None;
        self.initial_timed_out = false;
        self.remote_create_supported = false;
        self.fixed_source = None;
        self.create_requested = false;
    }
    pub fn owns_foreground_displays(&self) -> bool {
        !self.foreground_displays.is_empty()
            || self.uncertain_owners.contains(&LocalOwner::Foreground)
    }
    fn busy(&self) -> bool {
        self.worker.is_some() || self.pending.is_some()
    }
    fn local_mutations_blocked(&self) -> bool {
        self.local_owner
            .is_some_and(|owner| self.uncertain_owners.contains(&owner))
    }
    fn message(&mut self, kind: Kind, message: String) {
        self.feedback.report(Scope::VirtualDisplays, kind, &message);
        self.notice = message;
        self.notice_changed = true;
    }
    fn expire_notice(&mut self, now: Instant) {
        if self.feedback.expire(now) {
            self.notice.clear();
            self.notice_changed = true;
        }
    }
    pub fn take_notice(&mut self) -> Option<String> {
        std::mem::take(&mut self.notice_changed).then(|| self.notice.clone())
    }
    fn forward_notice(&mut self, target: &mut String) {
        if let Some(notice) = self.take_notice() {
            // Expiring this operation must not erase another component's newer
            // stream notice. The legacy stream field still holds plain text.
            if !notice.is_empty() || *target == self.forwarded_notice {
                *target = notice.clone();
            }
            self.forwarded_notice = notice;
        }
    }
    pub fn open_local_selector(&mut self) {
        self.open = true;
        if !self.busy() {
            #[cfg(windows)] {self.local_selector=false;self.select_local_owner(LocalOwner::Background);self.local_initial_refresh=true;}
            #[cfg(not(windows))] {self.local_selector=false;self.select_local_owner(LocalOwner::Foreground);self.local_initial_refresh=true;}
        }
    }
    fn select_local_owner(&mut self, owner: LocalOwner) -> bool {
        if self.busy() {
            return false;
        }
        if self.local_owner != Some(owner) {
            self.deferred_request = None;
            self.status = None;
            self.displays.clear();
            self.editors.clear();self.submitted_editor=None;self.limit_draft=None;self.next_inventory_check=None;
            self.slots.clear();
            self.notice.clear();
            self.feedback.clear_scope(&Scope::VirtualDisplays);
            self.details.clear();
            self.preparation = None;
            self.next_preparation_check = None;
            self.reinstall_confirmation = false;
        }
        self.local_owner = Some(owner);
        true
    }
    pub fn open_local(&mut self, ctx: &egui::Context, owner: LocalOwner) {
        self.open = true;
        if !self.select_local_owner(owner) {
            return;
        }
        self.local_selector = false;
        self.local(ctx, Request::Inspect.into());
    }
    fn local(&mut self, ctx: &egui::Context, request: LocalRequest) {
        if self.busy() {
            if self.inspect_inflight && !matches!(&request, LocalRequest::Manage { request: Request::Inspect }) {
                self.deferred_request.get_or_insert(request);
            }
            return;
        }
        let Some(owner) = self.local_owner else {
            return;
        };
        if self.local_mutations_blocked()
            && !matches!(
                &request,
                LocalRequest::Manage {
                    request: Request::Inspect
                }
            )
        {
            return;
        }
        if administrator_required(owner) {
            self.request_background_setup();
            return;
        }
        self.driver_reinstalling = matches!(&request, LocalRequest::ReinstallDriver);
        let preparing = self.driver_reinstalling || matches!(&request, LocalRequest::Prepare | LocalRequest::Recover);
        self.inspect_inflight=matches!(&request,LocalRequest::Manage{request:Request::Inspect});
        if !self.inspect_inflight {
            self.details.clear();
            self.message(
                Kind::Progress,
                if self.driver_reinstalling {
                    uu_i18n::text("正在清理并重装虚拟显示器驱动…")
                } else if preparing {
                    uu_i18n::text("正在准备虚拟副屏，请等待本次操作完成。")
                } else {
                    uu_i18n::text("正在读取或更新虚拟副屏状态…")
                }.into(),
            );
        }
        self.start_worker(ctx, owner, preparing, move || local_request(request, owner));
    }
    fn check_driver(&mut self, ctx: &egui::Context) {
        self.driver_check_pending = true;
        self.details.clear();
        self.message(Kind::Progress, uu_i18n::text("正在检测虚拟显示器驱动…").into());
        self.local(ctx, Request::Inspect.into());
    }
    fn show_driver_reinstall_confirmation(&mut self, ctx: &egui::Context) {
        if !self.reinstall_confirmation {
            return;
        }
        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        crate::ui::back::window(ctx, "vdd-reinstall-confirmation", uu_i18n::text("清理并重装虚拟显示器驱动？"), &mut open).collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(uu_i18n::text("这会移除本配置的 Eclipse 虚拟显示器及其名称、规格和布局。正在串流这些显示器时，请先切换到其它显示器或断开对应会话。"));
                ui.horizontal(|ui| {
                    confirm = ui.add(crate::theme::danger_button(uu_i18n::text("清理并重装"))).clicked();
                    cancel = ui.add(crate::theme::secondary_button(uu_i18n::text("取消"))).clicked();
                });
            });
        if confirm || cancel || !open {
            self.reinstall_confirmation = false;
        }
        if confirm {
            self.local(ctx, LocalRequest::ReinstallDriver);
        }
    }
    fn prompt_driver_install(&mut self, display: Option<uu_core::virtual_display::LeaseId>) {
        self.driver_install_prompt = true;
        self.enable_after_install = display;
        self.details.clear();
        self.message(Kind::Info, String::new());
    }
    fn show_driver_install(&mut self, ctx: &egui::Context) {
        if !self.driver_install_prompt { return; }
        let mut open = true;
        let mut install = false;
        let mut cancel = false;
        crate::ui::back::window(ctx, "vdd-install-confirmation", uu_i18n::text("安装虚拟显示器驱动？"), &mut open).collapsible(false).resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(uu_i18n::text("尚未检测到虚拟显示器所需的驱动，是否安装并准备？"));
                ui.weak(uu_i18n::text(if self.enable_after_install.is_some() {
                    "安装完成后继续启用所选显示器。"
                } else { "本次只准备驱动，不会创建或启用显示器。" }));
                ui.horizontal(|ui| {
                    install = ui.add(crate::theme::primary_button(uu_i18n::text("安装驱动"))).clicked();
                    cancel = ui.add(crate::theme::secondary_button(uu_i18n::text("稍后"))).clicked();
                });
            });
        if install {
            self.driver_install_prompt = false;
            self.local(ctx, LocalRequest::Prepare);
        } else if cancel || !open {
            self.driver_install_prompt = false;
            self.enable_after_install = None;
        }
    }
    fn start_worker(
        &mut self,
        ctx: &egui::Context,
        owner: LocalOwner,
        preparing: bool,
        work: impl FnOnce() -> anyhow::Result<Response> + Send + 'static,
    ) {
        if self.busy() {
            return;
        }
        let context = ctx.clone();
        let (send, receive) = mpsc::channel();
        self.worker = Some(receive);
        self.worker_owner = Some(owner);
        self.worker_started = Some(Instant::now());
        self.worker_timed_out = false;
        self.worker_preparation = preparing;
        self.driver_check_pending |= preparing;
        std::thread::spawn(move || {
            let result = work().map_err(|error| local_error(&error));
            let _ = send.send(result);
            context.request_repaint();
        });
    }
    fn remote(&mut self, client: &Client, request: Request) {
        if matches!(request, Request::Inspect) && client.availability()!=uu_core::native_virtual_display::Availability::Ready {
            // Waiting for SCTP is not a failed driver operation. Retry only
            // this passive read once the negotiated channel can be opened.
            self.next_inventory_check=(client.availability()==uu_core::native_virtual_display::Availability::Connecting)
                .then(||Instant::now()+Duration::from_millis(200));
            return;
        }
        if self.busy() && self.inspect_inflight && !matches!(&request, Request::Inspect) {
            self.deferred_request.get_or_insert(request.into());
            return;
        }
        if self.busy() || (self.remote_inventory_uncertain && !matches!(&request, Request::Inspect))
        {
            return;
        }
        let inspect = matches!(&request, Request::Inspect);
        match client.request(request) {
            Ok(id) => {
                self.pending = Some((id, Instant::now()));
                self.inspect_inflight=inspect;
                self.pending_timed_out = false;
                if !inspect {
                    self.remote_refresh_attempted = false;
                    self.details.clear();
                    self.message(Kind::Progress, uu_i18n::text("正在管理虚拟副屏…").into());
                }
            }
            Err(error) => self.message(Kind::Error, error.to_string()),
        }
    }
    pub(super) fn supports_replace(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.supports_replace)
    }
    pub(super) fn active_displays(&self) -> &[Display] {
        &self.displays
    }
    pub(super) fn is_busy(&self) -> bool {
        self.busy()
    }
    pub(super) fn pending_replace_kind(&self) -> Option<bool> {
        self.pending_replace
            .map(|kind| matches!(kind, PendingReplace::Replace))
    }
    pub(super) fn pending_replace_active(&self) -> bool {
        self.pending_replace.is_some()
    }
    pub(super) fn take_swap_begin(&mut self) -> Option<(String, bool)> {
        self.swap_begin.take()
    }
    pub(super) fn take_swap_target_source(&mut self) -> Option<String> {
        self.swap_target_source.take()
    }
    pub(super) fn take_swap_failed(&mut self) -> bool {
        std::mem::take(&mut self.swap_failed)
    }
    pub(super) fn replace_current(
        &mut self,
        client: &Client,
        spec: Spec,
        target_source: Option<String>,
    ) -> Result<String, String> {
        self.submit_replace(
            client,
            Request::ReplaceCurrent { spec, target_source },
            uu_i18n::text("正在用本地比例虚拟屏替换当前显示器…"),
            PendingReplace::Replace,
        )
    }
    pub(super) fn restore_replaced(
        &mut self,
        client: &Client,
        id: uu_core::virtual_display::LeaseId,
    ) -> Result<String, String> {
        self.submit_replace(
            client,
            Request::RestoreReplaced { id },
            uu_i18n::text("正在恢复原物理显示器…"),
            PendingReplace::Restore(id),
        )
    }
    fn submit_replace(
        &mut self,
        client: &Client,
        request: Request,
        progress: &str,
        kind: PendingReplace,
    ) -> Result<String, String> {
        if self.busy() && !self.inspect_inflight {
            return Err(uu_i18n::text("另一项虚拟显示器操作尚未完成，请稍候").into());
        }
        match client.request(request) {
            Ok(id) => {
                self.pending = Some((id, Instant::now()));
                self.inspect_inflight = false;
                self.pending_timed_out = false;
                self.pending_replace = Some(kind);
                self.swap_failed = false;
                self.remote_refresh_attempted = false;
                self.details.clear();
                self.message(Kind::Progress, progress.into());
                Ok(progress.into())
            }
            Err(error) => {
                let msg = error.to_string();
                self.message(Kind::Error, msg.clone());
                Err(msg)
            }
        }
    }
    pub fn open_remote(&mut self, client: &Client) {
        self.open = true;
        self.remote(client, Request::Inspect);
    }
    fn receive(&mut self, response: Response, owner: Option<LocalOwner>) {
        if matches!(&response, Response::Snapshot { .. }) {
            if let Some(owner) = owner {
                self.uncertain_owners.remove(&owner);
            }
        }
        if matches!(&response, Response::Error { .. }) {
            if let Some(owner) = owner {
                self.uncertain_owners.insert(owner);
            }
        }
        if owner == Some(LocalOwner::Foreground) {
            match &response {
                Response::Snapshot { displays, .. } => {
                    self.foreground_displays = displays.iter().filter(|d|d.enabled||d.cleanup_pending).map(|display| display.id).collect()
                }
                Response::Created { display } => {
                    if display.enabled||display.cleanup_pending {self.foreground_displays.insert(display.id);}
                }
                Response::Removed { id, .. } => {
                    self.foreground_displays.remove(id);
                }
                Response::Error { .. } => {}
            }
        }
        // A controller reset may finish an old local worker. Preserve lease
        // ownership bookkeeping without applying its result to another scope.
        if owner.is_some() && owner != self.local_owner {
            return;
        }
        match response {
            Response::Snapshot {
                status,
                displays,
                slots,
            } => {
                if owner.is_none() {
                    self.remote_inventory_uncertain = false;
                    self.remote_refresh_requested = false;
                    self.remote_refresh_attempted = false;
                }
                self.preparation = status.preparation.clone();
                if self.preparation.as_ref().is_some_and(|s| s.error.is_some()) && !self.inspect_inflight {
                    self.details_open_requested = true;
                }
                self.next_preparation_check = self
                    .preparation
                    .as_ref()
                    .filter(|s| s.queued && preparation_ui::active(s))
                    .map(|_| Instant::now() + Duration::from_secs(1));
                if self.limit_draft==Some(status.limit) {self.limit_draft=None;}
                self.status = Some(status);
                // The passive inspection ahead of a confirmed install must not consume
                // the display to enable, even if it still sees the missing package.
                let awaiting_install = self.driver_install_prompt
                    || matches!(self.deferred_request, Some(LocalRequest::Prepare));
                if !awaiting_install && self.status.as_ref().is_some_and(driver_ready) {
                    if let Some(id) = self.enable_after_install.take() {
                        self.deferred_request = Some(Request::SetEnabled { id, enabled: true }.into());
                    }
                } else if !awaiting_install && self.preparation.as_ref().is_none_or(|s| !preparation_ui::active(s)) {
                    self.enable_after_install = None;
                }
                if !self.inspect_inflight {
                    if let Some(id)=self.submitted_editor.take() {
                        if self.editors.get(&id).is_some_and(|draft|displays.iter().any(|display|display.id==draft.id && display.spec==draft.spec && (draft.name.trim().is_empty() || display.name==draft.name.trim()))) {
                            self.editors.remove(&id);
                        }
                    }
                }
                self.editors.retain(|id,_|displays.iter().any(|display|display.id==*id));
                self.displays = displays;
                self.slots = slots;
                self.next_inventory_check=Some(Instant::now()+Duration::from_secs(2));
                if !self.inspect_inflight {
                    if !self.driver_check_pending {
                        self.message(Kind::Info, String::new());
                        self.details.clear();
                    }
                }
                if self.driver_check_pending {
                    let status=self.status.as_ref().unwrap();
                    let (kind,message)=driver_check_feedback(status);
                    self.driver_check_pending=status.preparation.as_ref().is_some_and(preparation_ui::active);
                    self.message(kind,message);
                    self.details=self.preparation.as_ref().and_then(|s|s.error.clone()).unwrap_or_default();
                }
            }
            Response::Created { display } => {
                if self.startup.is_some() {
                    self.startup = Some(Startup::Finished);
                }
                let is_replacement = display.replaced_display.is_some();
                self.pending_replace = None;
                if is_replacement {
                    self.swap_target_source = Some(display.source.clone());
                } else if matches!(display.owner, Owner::Session(_)) {
                    self.source = Some((display.source.clone(), Instant::now()));
                    self.source_timed_out = false;
                }
                let enabled=display.enabled;
                self.displays.retain(|d| d.id != display.id);
                self.displays.push(display);
                self.message(
                    Kind::Success,
                    uu_i18n::text(if is_replacement {
                        "已用本地比例虚拟屏替换当前显示器，正在切换画面…"
                    } else if enabled {
                        "虚拟副屏已创建"
                    } else if cfg!(windows) {
                        "显示器配置已添加，点击启用连接到 Windows"
                    } else {
                        "显示器配置已添加，点击启用创建虚拟输出"
                    })
                    .into(),
                );
                // Capacity changed. Ask explicitly before the next creation.
                if !is_replacement {
                    self.status = None;
                }
                self.preparation = None;
                self.next_preparation_check = None;
                self.details.clear();
                self.next_inventory_check=Some(Instant::now());
            }
            Response::Removed { id, restored_source } => {
                let was_replacement = restored_source.is_some()
                    || self
                        .displays
                        .iter()
                        .find(|d| d.id == id)
                        .is_some_and(|d| d.replaced_display.is_some());
                self.pending_replace = None;
                if let Some(source) = restored_source {
                    self.swap_target_source = Some(source);
                }
                self.displays.retain(|d| d.id != id);
                self.editors.remove(&id);
                if !was_replacement {
                    self.status = None;
                }
                self.preparation = None;
                self.next_preparation_check = None;
                self.details.clear();
                self.message(
                    Kind::Success,
                    uu_i18n::text(if was_replacement {
                        "已恢复原物理显示器"
                    } else {
                        "虚拟副屏已移除"
                    })
                    .into(),
                );
                self.next_inventory_check=Some(Instant::now());
            }
            Response::Error { message } => {
                self.enable_after_install = None;
                self.driver_check_pending=false;
                self.submitted_editor=None;
                if self.pending_replace.take().is_some() {
                    self.swap_failed = true;
                }
                if self.startup.is_some() {
                    self.startup = Some(Startup::Finished);
                }
                self.status = None;
                self.preparation = None;
                self.next_preparation_check = None;
                if owner.is_none() {
                    self.remote_inventory_uncertain = true;
                    self.remote_refresh_requested = !self.remote_refresh_attempted;
                }
                let summary = message
                    .lines()
                    .next()
                    .filter(|line| !line.trim().is_empty())
                    .unwrap_or_else(|| uu_i18n::text("虚拟副屏操作未完成，请检查后台状态或查看诊断详情。"))
                    .to_owned();
                self.details = message;
                self.details_open_requested = true;
                self.message(Kind::Error, summary);
            }
        }
    }
    pub fn poll(&mut self, client: Option<&Client>) {
        self.expire_notice(Instant::now());
        self.poll_startup();
        if let Some(receiver) = &self.worker {
            match receiver.try_recv() {
                Ok(result) => {
                    self.worker = None;
                    self.worker_started = None;
                    self.worker_timed_out = false;
                    let owner = self.worker_owner.take();
                    let reinstalling = std::mem::take(&mut self.driver_reinstalling);
                    match result {
                        Ok(response) => {
                            let reinstalled = reinstalling && owner == self.local_owner
                                && matches!(&response, Response::Snapshot { status, .. } if status.driver_present);
                            self.receive(response, owner);
                            if reinstalled {
                                self.message(Kind::Success, uu_i18n::text("虚拟显示器驱动已重装，可以添加新的显示器。").into());
                            }
                        }
                        Err(error) => {
                            self.enable_after_install = None;
                            self.driver_check_pending=false;
                            if owner == Some(LocalOwner::Foreground) {
                                if let Some(id) = error.retained_lease {
                                    self.foreground_displays.insert(id);
                                }
                            }
                            if error.submitted_unknown {
                                if let Some(owner) = owner {
                                    self.uncertain_owners.insert(owner);
                                }
                            }
                            if owner == self.local_owner {
                                self.details = error.details;
                                self.details_open_requested = true;
                                if let Some(preparation) = error.preparation {
                                    self.next_preparation_check = (preparation.queued
                                        && preparation_ui::active(&preparation))
                                    .then(|| Instant::now() + Duration::from_secs(1));
                                    self.preparation = Some(preparation);
                                }
                                self.message(Kind::Error, error.message);
                            }
                        }
                    }
                    self.worker_preparation = false;
                    self.inspect_inflight=false;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.enable_after_install = None;
                    self.worker = None;
                    self.inspect_inflight=false;
                    self.worker_started = None;
                    self.worker_timed_out = false;
                    self.worker_preparation = false;
                    self.driver_reinstalling = false;
                    let owner = self.worker_owner.take();
                    if let Some(owner) = owner {
                        self.uncertain_owners.insert(owner);
                    }
                    if owner == self.local_owner {
                        self.message(Kind::Error, uu_i18n::text("虚拟副屏管理线程已停止").into());
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.worker.is_some()
            && self.worker_owner == self.local_owner
            && !self.worker_timed_out
            && self
                .worker_started
                .is_some_and(|at| at.elapsed() > uu_core::native_virtual_display::OPERATION_TIMEOUT)
        {
            self.worker_timed_out = true;
            self.message(
                Kind::Progress,
                uu_i18n::text(
                    "操作仍在等待后台确认，请保留本次请求；等待提示不会取消准备，也不会自动重试。",
                )
                .into(),
            );
        }
        if let Some((id, started)) = self.pending {
            if let Some(response) = client.and_then(|client| client.take_response(id)) {
                self.pending = None;
                self.pending_timed_out = false;
                self.receive(response, None);
                self.inspect_inflight=false;
            } else if started.elapsed() > uu_core::native_virtual_display::OPERATION_TIMEOUT
                && !self.pending_timed_out
            {
                // A timeout does not cancel the host operation. Keep its ID
                // and the admission gate until the late reply or disconnect.
                self.pending_timed_out = true;
                self.message(
                    Kind::Progress,
                    uu_i18n::text(
                        "虚拟副屏操作尚未确认，正在等待回执；确认前不能再次操作，断开连接仍会清理临时屏",
                    )
                    .into(),
                );
            }
        }
        if let Some(client) = client {
            if let Some(updated) = client.catalog_updated() {
                if self.last_synced_snapshot.is_none_or(|prev| updated > prev) {
                    self.last_synced_snapshot = Some(updated);
                    if let Some((status, displays)) = client.snapshot() {
                        let settled = self.pending.zip(self.pending_replace).and_then(
                            |((_, started), kind)| {
                                if updated <= started {
                                    return None;
                                }
                                match kind {
                                    PendingReplace::Replace => displays
                                        .iter()
                                        .find(|d| {
                                            d.replaced_display.is_some()
                                                && !self.displays.iter().any(|old| old.id == d.id)
                                        })
                                        .map(|d| (true, Some(d.source.clone()))),
                                    PendingReplace::Restore(restore_id) => {
                                        (!displays.iter().any(|d| d.id == restore_id))
                                            .then_some((false, None))
                                    }
                                }
                            },
                        );
                        if !self.open || settled.is_some() {
                            self.status = Some(status);
                            self.displays = displays;
                        }
                        if let Some((replacing, target_source)) = settled {
                            self.pending_replace = None;
                            self.pending = None;
                            self.pending_timed_out = false;
                            self.inspect_inflight = false;
                            if let Some(src) = target_source {
                                self.swap_target_source = Some(src);
                            }
                            self.message(
                                Kind::Success,
                                uu_i18n::text(if replacing {
                                    "已用本地比例虚拟屏替换当前显示器"
                                } else {
                                    "已恢复原物理显示器"
                                })
                                .into(),
                            );
                        }
                    }
                }
            }
        }
        if !self.source_timed_out
            && self
                .source
                .as_ref()
                .is_some_and(|(_, started)| started.elapsed() > Duration::from_secs(12))
        {
            self.source_timed_out = true;
            if self.startup.is_some() {
                // A late catalog may still confirm this exact created target.
                self.message(
                    Kind::Progress,
                    uu_i18n::text("仍在等待临时虚拟屏进入显示目录，可关闭此标签取消").into(),
                );
            } else {
                self.source = None;
                self.message(
                    Kind::Error,
                    uu_i18n::text("虚拟屏已创建，但显示目录尚未更新，请重新选择显示器").into(),
                );
            }
        }
    }
    fn prepare_interaction(&mut self, ctx: &egui::Context, client: Option<&Client>) {
        self.feedback.tick(ctx);
        if !self.busy() {
            if let Some(request) = self.deferred_request.take() {
                if let Some(client) = client {
                    if let LocalRequest::Manage { request } = request { self.remote(client, request); }
                } else { self.local(ctx, request); }
            }
        }
        if client.is_none() && self.local_initial_refresh && !self.busy() {
            self.local_initial_refresh=false;
            self.local(ctx,Request::Inspect.into());
        }
        if !self.busy() && self.next_inventory_check.is_some_and(|at|Instant::now()>=at) {
            self.next_inventory_check=None;
            if let Some(client)=client {self.remote(client,Request::Inspect);}
            else {self.local(ctx,Request::Inspect.into());}
        }
        if let Some(at)=self.next_inventory_check {ctx.request_repaint_after(at.saturating_duration_since(Instant::now()));}
        if let Some(client) = client {
            if self.take_remote_refresh_request() {
                self.remote(client, Request::Inspect);
            }
        }
        if self.preparation_refresh_due(Instant::now()) {
            self.next_preparation_check = None;
            if let Some(client) = client {
                self.remote(client, Request::Inspect);
            } else {
                self.local(ctx, Request::Inspect.into());
            }
        }
    }
    pub fn show_background_inline(&mut self, ui: &mut egui::Ui) {
        self.open = true;
        if self.local_owner != Some(LocalOwner::Background) {
            if !self.select_local_owner(LocalOwner::Background) {
                return;
            }
            self.local_initial_refresh = true;
        }
        let ctx = ui.ctx().clone();
        self.prepare_interaction(&ctx, None);
        self.contents(ui, &ctx, None, true);
    }
    pub fn show(&mut self, ctx: &egui::Context, client: Option<&Client>) {
        if !self.open {
            return;
        }
        self.prepare_interaction(ctx, client);
        let mut open = self.open;
        let id = egui::Id::new(("virtual-display-manager", ctx.viewport_id()));
        crate::ui::back::window(ctx, id, uu_i18n::text("虚拟副屏"), &mut open)
            .collapsible(false)
            .default_width(760.)
            .show(ctx, |ui| self.contents(ui, ctx, client, false));
        self.open = open;
        if !open && self.driver_install_prompt {
            self.driver_install_prompt = false;
            self.enable_after_install = None;
        }
    }
    fn contents(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        client: Option<&Client>,
        embedded: bool,
    ) {
        let busy = (self.busy() && !self.inspect_inflight) || self.deferred_request.is_some();
        let remote_ready=client.is_none_or(|client|client.availability()==uu_core::native_virtual_display::Availability::Ready);
        let can_edit=!busy&&remote_ready;
        let inventory_uncertain = if client.is_some() {
            self.remote_inventory_uncertain
        } else {
            self.local_mutations_blocked()
        };
        let mutations_blocked = inventory_uncertain || self.driver_install_prompt || self.reinstall_confirmation;
        let _background_unavailable = client.is_none()
            && self.local_owner == Some(LocalOwner::Background)
            && self.status.is_none()
            && self.preparation.is_none()
            && !self.details.is_empty();
        let mut command = None;
        let local_command:Option<LocalRequest> = None;
        let mut selected_owner = None;
        let mut preparation_action = None;
        ui.horizontal(|ui| {
            crate::theme::section_title(ui, uu_i18n::text("虚拟显示器"));
            if !self.displays.is_empty() {
                crate::theme::pill(ui, &self.displays.len().to_string(), crate::theme::Tone::Info);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let supports_catalog=self.status.as_ref().is_some_and(|s|s.supports_catalog);
                if ui.add_enabled(can_edit&&!mutations_blocked&&supports_catalog&&self.displays.len()<16,crate::theme::primary_button("＋")).on_hover_text(uu_i18n::text(if cfg!(windows) {"添加显示器配置；启用后才会出现在 Windows 显示设置中"} else {"添加虚拟显示器配置；启用后在 Sway 中创建输出"})).clicked() {
                    command=Some(Request::Add);
                }
                if ui.add_enabled(!busy&&remote_ready, crate::theme::secondary_button(uu_i18n::text("刷新"))).clicked() {
                    command = Some(Request::Inspect);
                }
                if busy {
                    ui.spinner();
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            });
        });
        ui.add_space(8.);
        if let Some(message)=client.and_then(|client|client.availability().message()) {ui.weak(message);}
        if let Some(status)=self.status.as_ref().filter(|status|!status.supported) {
            ui.weak(if status.explanation.is_empty() { uu_i18n::text("当前环境不支持虚拟显示器。") } else { status.explanation.as_str() });
        }
        if client.is_none() && self.local_selector && !embedded {
            ui.strong(uu_i18n::text("选择管理对象"));
            ui.horizontal_wrapped(|ui| {
                for owner in [LocalOwner::Foreground, LocalOwner::Background] {
                    if ui.add_enabled(!busy&&!self.driver_install_prompt, egui::SelectableLabel::new(self.local_owner == Some(owner), owner.label())).clicked() {
                        selected_owner = Some(owner);
                    }
                }
            });
            if busy { ui.weak(uu_i18n::text("操作完成前，管理对象保持不变。")); }
            ui.separator();
        }
        if inventory_uncertain {ui.weak(uu_i18n::text("上一次操作结果未知，请刷新确认后再操作。"));}
        if self.status.as_ref().is_some_and(|s|!s.supports_catalog) {
            ui.weak(uu_i18n::text("请更新主机服务，以使用显示器配置列表和启用、禁用操作。"));
        }
        self.feedback.show(ui, Scope::VirtualDisplays);
        ui.add_space(4.);
        if self.displays.is_empty() && remote_ready {
            ui.weak(uu_i18n::text("点击右上角加号添加显示器配置，编辑后点击启用。"));
        }
        let displays=self.displays.clone();
        let mut save_edit=None;
        let mut list = egui::ScrollArea::vertical();
        if !embedded {
            list = list.max_height(300.);
        }
        let client_is_none=client.is_none();
        let supports_lifetimes=self.status.as_ref().is_some_and(|s|s.supports_lifetimes);
        let supports_configuration=self.status.as_ref().is_some_and(|s|s.supports_configuration);
        let supports_catalog=self.status.as_ref().is_some_and(|s|s.supports_catalog);
        let local_hint = client.map(|_| crate::window::virtual_display_local_mode_hint(ctx, ui.ctx().viewport_id()));
        list.auto_shrink([false, true]).show(ui, |ui| {
            for display in &displays {
                let fixed_current=client.is_some() && self.fixed_source.as_ref()==Some(&display.source);
                let original=DisplayEditor::from(display);
                let mut draft=self.editors.get(&display.id).cloned().unwrap_or_else(||original.clone());
                let mut cancel=false;
                ui.push_id(display.id.0,|ui|{
                    use crate::theme;
                    theme::card(ui.visuals()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let wide = ui.available_width() >= 960.;
                        if !wide {
                            ui.add_enabled_ui(can_edit && supports_configuration, |ui| draft.properties(ui, false));
                        }
                        ui.horizontal_wrapped(|ui| {
                            if wide {
                                ui.add_enabled_ui(can_edit && supports_configuration, |ui| draft.properties(ui, true));
                            }
                            let dirty = draft != original;
                            let can_save = supports_configuration && can_edit && !mutations_blocked;
                            if let Some(hint) = local_hint {
                                match match_local_screen(ui, &original, hint, dirty, can_save) {
                                    Ok(Some(edit)) => save_edit = Some(edit),
                                    Ok(None) => {}
                                    Err(message) => self.message(Kind::Info, uu_i18n::text(message).into()),
                                }
                            }
                            if ui.add_enabled(dirty&&can_save,crate::theme::primary_button(uu_i18n::text("保存")))
                                .on_hover_text(uu_i18n::text(if cfg!(windows) {
                                    "保存名称和规格。已连接的虚拟显示器会在 Windows 中应用新规格。"
                                } else {
                                    "保存名称和规格。已连接的虚拟显示器会立即应用新规格。"
                                })).clicked() {
                                save_edit=Some(draft.clone());
                            }
                            if dirty && ui.add_enabled(!busy,crate::theme::secondary_button(uu_i18n::text("还原修改"))).clicked() {cancel=true;}
                            if let Some(phys) = &display.replaced_display {
                                theme::pill(
                                    ui,
                                    &uu_i18n::format!("替换物理屏：{phys}"),
                                    theme::Tone::Info,
                                );
                                if ui
                                    .add_enabled(
                                        can_edit && !mutations_blocked,
                                        theme::primary_button(uu_i18n::text("恢复原物理屏")),
                                    )
                                    .on_hover_text(uu_i18n::text("关闭此临时替换虚拟屏，并恢复原来的物理显示器与桌面布局。"))
                                    .clicked()
                                {
                                    command = Some(Request::RestoreReplaced { id: display.id });
                                }
                            } else {
                                if ui.add_enabled(can_edit&&!mutations_blocked&&supports_catalog&&!dirty&&!display.device_present()&&!display.cleanup_pending,crate::theme::primary_button(uu_i18n::text("启用"))).on_hover_text(uu_i18n::text(if cfg!(windows) {"将设备添加到 Windows；编辑后的属性请先保存。"} else {"创建或恢复此虚拟输出；编辑后的属性请先保存。"})).clicked() {command=Some(Request::SetEnabled{id:display.id,enabled:true});}
                                if ui.add_enabled(can_edit&&!mutations_blocked&&supports_catalog&&display.enabled&&!fixed_current,crate::theme::secondary_button(uu_i18n::text("禁用"))).on_hover_text(uu_i18n::text(if cfg!(windows) {"从 Windows 移除设备，保留此配置和上次位置。"} else {"从桌面隐藏此输出，保留配置和上次位置。"})).clicked() {command=Some(Request::SetEnabled{id:display.id,enabled:false});}
                                if ui.add_enabled(can_edit&&!mutations_blocked&&!fixed_current,theme::danger_button(if display.cleanup_pending {uu_i18n::text("重试删除")}else{uu_i18n::text("删除")}))
                                    .on_disabled_hover_text(uu_i18n::text("关闭此串流标签即可断开并移除它的临时虚拟屏")).clicked() {
                                    command=Some(Request::Remove{id:display.id});
                                }
                            }
                        });
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            if display.replaced_display.is_none() {
                                let mut temporary=!display.persistent;
                                if ui.add_enabled_ui(can_edit&&!mutations_blocked&&(client_is_none||supports_lifetimes),|ui|crate::theme::compact_switch(ui,&mut temporary,uu_i18n::text("断开串流后自动禁用"))).inner.changed() {
                                    command=Some(Request::SetPersistent{id:display.id,persistent:!temporary});
                                }
                                let mut restore=display.restore_layout;
                                if ui.add_enabled_ui(can_edit&&!mutations_blocked&&supports_catalog,|ui|crate::theme::compact_switch(ui,&mut restore,uu_i18n::text("恢复上次布局"))).inner.on_hover_text(uu_i18n::text(if cfg!(windows) {"创建设备时优先恢复此屏上次位置，否则向主屏右侧扩展。不改变已有设备在 Windows 中的连接状态。"} else {"恢复虚拟输出时优先使用上次位置，否则向现有输出右侧扩展。"})).changed() {
                                    command=Some(Request::SetRestoreLayout{id:display.id,restore});
                                }
                            }
                            let tone = if display.cleanup_pending || display.detached || (display.enabled && !display.active) {
                                theme::Tone::Warning
                            } else if display.active {
                                theme::Tone::Success
                            } else {
                                theme::Tone::Neutral
                            };
                            let status = theme::pill(ui, uu_i18n::text(if display.cleanup_pending {
                                "等待清理"
                            } else if display.detached {
                                if cfg!(windows) { "已启用 · Windows 已断开" } else { "已启用 · 桌面已断开" }
                            } else if display.active {
                                "已启用"
                            } else if display.enabled {
                                "未检测到设备，可重试启用"
                            } else {
                                "已禁用"
                            }), tone);
                            if display.detached {
                                status.on_hover_text(uu_i18n::text(if cfg!(windows) {
                                    "设备仍在 Windows 显示设置中。选择扩展桌面即可重新连接。"
                                } else {
                                    "桌面暂时未枚举到此虚拟输出；恢复后会继续使用它。"
                                }));
                            } else if let Some(actual)=display.actual {
                                status.on_hover_text(format!("{} × {} · {} Hz",actual.width,actual.height,actual.refresh_millihz as f64/1000.));
                            }
                        });
                        if !supports_configuration {
                            ui.weak(uu_i18n::text("当前后台尚不支持属性编辑，请更新并重启后台服务。"));
                        }
                        if let Some(error)=&display.last_error {
                            ui.collapsing(uu_i18n::text("诊断详情"),|ui|{ui.monospace(error);});
                        }
                    });
                });
                if cancel||draft==original {self.editors.remove(&display.id);}
                else {self.editors.insert(display.id,draft);}
            }
        });
        if let Some(draft)=save_edit {
            self.submitted_editor=Some(draft.id);
            command=Some(Request::Configure{id:draft.id,name:draft.name,spec:draft.spec});
        }
        if client.is_none() {
            egui::CollapsingHeader::new(uu_i18n::text(if cfg!(windows) {"驱动与诊断"} else {"状态与诊断"})).id_salt("vdd-driver-actions").show(ui,|ui| {
                if let Some(status)=&self.preparation {ui.weak(uu_core::native_virtual_display::preparation_message(status));}
                if ui.add_enabled(!busy&&!self.driver_install_prompt&&!self.reinstall_confirmation,crate::theme::secondary_button(uu_i18n::text(if cfg!(windows) {"检测驱动"} else {"检测状态"}))).clicked() {self.check_driver(ctx);}
                if self.status.as_ref().is_some_and(driver_missing)
                    && ui.add_enabled(!busy && !mutations_blocked, crate::theme::primary_button(uu_i18n::text("安装驱动"))).clicked()
                {
                    self.prompt_driver_install(None);
                }
                if self.preparation.as_ref().is_some_and(|s|s.phase==uu_core::virtual_display::preparation::Phase::RecoveryPending) && ui.add_enabled(!busy&&!mutations_blocked,crate::theme::secondary_button(uu_i18n::text("修复未完成的驱动操作"))).clicked() {preparation_action=Some(preparation_ui::Action::Recover);}
                if cfg!(windows) && self.local_owner == Some(LocalOwner::Background)
                    && ui.add_enabled(!busy && !mutations_blocked, crate::theme::secondary_button(uu_i18n::text("清理并重装驱动"))).clicked()
                {
                    self.reinstall_confirmation = true;
                }
            });
        }
        let provider_error=self.preparation.as_ref().and_then(|s|s.error.as_deref());
        // Typed preparation states already have localized explanations above.
        // The generic legacy text may describe a different installed driver.
        let explanation=self.status.as_ref().filter(|s|s.preparation.is_none()).map(|s|s.explanation.as_str()).filter(|s|!s.is_empty());
        if !self.details.is_empty()||provider_error.is_some()||explanation.is_some(){
            egui::CollapsingHeader::new(uu_i18n::text("诊断详情"))
                .id_salt("virtual-display-details")
                .open(std::mem::take(&mut self.details_open_requested).then_some(true))
                .default_open(provider_error.is_some()||!self.details.is_empty()).show(ui,|ui|{
                if ui.add(crate::theme::secondary_button(uu_i18n::text("复制详情"))).clicked() {
                    let mut lines=vec![self.notice.as_str(),self.details.as_str()];
                    if let Some(error)=provider_error {if error!=self.details {lines.push(error);}}
                    if let Some(explanation)=explanation {lines.push(explanation);}
                    let report=lines.into_iter().filter(|line|!line.is_empty()).collect::<Vec<_>>().join("\n\n");
                    ui.output_mut(|output|output.copied_text=report);
                }
                if !self.details.is_empty(){ui.monospace(&self.details);}
                if let Some(error)=provider_error{if error!=self.details{ui.monospace(error);}}
                if let Some(explanation)=explanation{ui.monospace(explanation);}
            });
        }
        if let Some(owner) = selected_owner {
            if self.select_local_owner(owner) {
                self.local(ctx, Request::Inspect.into());
            }
        }
        if let Some(command) = command {
            if let Some(client) = client {
                if matches!(command, Request::Create { .. }) {
                    self.create_requested = true;
                } else if let Request::RestoreReplaced { id } = command {
                    let current_src = self
                        .displays
                        .iter()
                        .find(|d| d.id == id && d.replaced_display.is_some())
                        .filter(|d| {
                            self.fixed_source
                                .as_deref()
                                .is_some_and(|s| s.eq_ignore_ascii_case(&d.source))
                        })
                        .map(|d| d.source.clone());
                    if self.restore_replaced(client, id).is_ok() {
                        if let Some(src) = current_src {
                            self.swap_begin = Some((src, false));
                        }
                    }
                } else {
                    self.remote(client, command);
                }
            } else {
                if let Request::SetEnabled { id, enabled: true } = command {
                    if self.status.as_ref().is_some_and(driver_missing) {
                        self.prompt_driver_install(Some(id));
                        self.show_driver_install(ctx);
                        return;
                    }
                }
                let command=match command {
                    Request::Create{spec}=>LocalRequest::CreateManual{spec,persistent:self.persistent_new.unwrap_or(true)},
                    Request::SetLimit{limit}=>LocalRequest::SetLimit{limit},
                    other=>other.into(),
                };
                self.local(ctx, command);
            }
        }
        if let Some(command)=local_command{self.local(ctx,command);}
        if let Some(action) = preparation_action {
            match action {
                preparation_ui::Action::Prepare => self.local(ctx, LocalRequest::Prepare),
                preparation_ui::Action::Recover => self.local(ctx, LocalRequest::Recover),
                preparation_ui::Action::BackgroundSetup => self.request_background_setup(),
            }
        }
        self.show_driver_install(ctx);
        self.show_driver_reinstall_confirmation(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_driver_check_reports_waiting_then_ready_and_passive_refresh_keeps_the_notice() {
        use uu_core::virtual_display::preparation::Phase;
        let mut state=State::generated_preview();state.driver_check_pending=true;
        let mut status=state.status.clone().unwrap();
        status.preparation=Some(preparation(Phase::WaitingForIdle,true));
        state.receive(Response::Snapshot{status:status.clone(),displays:vec![],slots:vec![]},Some(LocalOwner::Background));
        assert!(state.driver_check_pending);assert_eq!(state.feedback.current(&Scope::VirtualDisplays).unwrap().kind,Kind::Progress);
        status.preparation=Some(preparation(Phase::Ready,false));state.inspect_inflight=true;
        state.receive(Response::Snapshot{status:status.clone(),displays:vec![],slots:vec![]},Some(LocalOwner::Background));
        assert!(!state.driver_check_pending);assert_eq!(state.feedback.current(&Scope::VirtualDisplays).unwrap().kind,Kind::Success);
        let notice=state.feedback.clone();state.receive(Response::Snapshot{status,displays:vec![],slots:vec![]},Some(LocalOwner::Background));
        assert!(state.feedback==notice);
        let mut status=state.status.clone().unwrap();status.driver_present=false;status.preparation=None;
        #[cfg(windows)]
        assert_eq!(driver_check_feedback(&status).0,Kind::Info);
        #[cfg(not(windows))]
        assert_eq!(driver_check_feedback(&status).0,Kind::Error);
    }
    #[test]
    fn checking_the_driver_does_not_prompt_to_install() {
        use uu_core::virtual_display::preparation::Phase;
        let mut state=State::generated_preview();
        let mut status=state.status.clone().unwrap();
        status.driver_present=false;
        status.preparation=Some(preparation(Phase::NeedsDriver,false));
        let snapshot=|status|Response::Snapshot{status,displays:vec![],slots:vec![]};
        state.inspect_inflight=true;
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(!state.driver_install_prompt, "opening the page never offers installation");
        state.driver_check_pending=true;
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(!state.driver_install_prompt && !state.driver_check_pending);
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(!state.driver_install_prompt, "passive polls do not trigger installation");
        status.preparation=Some(preparation(Phase::RecoveryPending,false));
        state.driver_check_pending=true;
        state.receive(snapshot(status),Some(LocalOwner::Background));
        assert!(!state.driver_install_prompt, "unfinished operations require recovery, not another install");
    }
    #[test]
    fn only_confirmed_successful_installation_resumes_the_selected_enable_once() {
        use uu_core::virtual_display::preparation::Phase;
        let mut state=State::generated_preview();
        let id=uu_core::virtual_display::LeaseId(uuid::Uuid::new_v4());
        state.details="old reset failure".into();
        state.message(Kind::Error, "old reset failure".into());
        state.prompt_driver_install(Some(id));
        assert!(state.details.is_empty() && state.feedback.is_empty());
        let mut status=state.status.clone().unwrap();
        status.preparation=Some(preparation(Phase::Ready,false));
        let snapshot=|status|Response::Snapshot{status,displays:vec![],slots:vec![]};
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(state.deferred_request.is_none(), "external installation is not confirmation");
        state.driver_install_prompt=false;
        state.deferred_request=Some(LocalRequest::Prepare);
        status.driver_present=false;
        status.preparation=None;
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert_eq!(state.enable_after_install,Some(id), "a pending inventory read is not an install result");
        assert!(matches!(state.deferred_request.take(), Some(LocalRequest::Prepare)));
        status.driver_present=true;
        status.preparation=Some(preparation(Phase::Preparing,true));
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(state.deferred_request.is_none());
        status.preparation=Some(preparation(Phase::Ready,false));
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(matches!(state.deferred_request.take(),Some(LocalRequest::Manage{request:Request::SetEnabled{id:got,enabled:true}})if got==id));
        state.receive(snapshot(status.clone()),Some(LocalOwner::Background));
        assert!(state.deferred_request.is_none());
        state.enable_after_install=Some(id);
        status.preparation=Some(preparation(Phase::Failed,false));
        state.receive(snapshot(status),Some(LocalOwner::Background));
        assert!(state.enable_after_install.is_none() && state.deferred_request.is_none());
    }
    fn preparation(
        phase: uu_core::virtual_display::preparation::Phase,
        queued: bool,
    ) -> uu_core::virtual_display::preparation::Status {
        uu_core::virtual_display::preparation::Status {
            phase,
            configured_capacity: Some(16),
            targets: 1,
            available: 0,
            requested_capacity: 16,
            queued,
            error: None,
        }
    }
    #[test]
    fn local_sixty_second_notice_keeps_the_worker_and_accepts_a_late_snapshot() {
        let (send, receive) = mpsc::channel();
        let mut state = State {
            local_owner: Some(LocalOwner::Background),
            worker_owner: Some(LocalOwner::Background),
            worker: Some(receive),
            worker_started: Some(Instant::now() - Duration::from_secs(61)),
            worker_preparation: true,
            ..Default::default()
        };
        state.poll(None);
        assert!(state.worker.is_some() && state.worker_timed_out);
        assert!(state.take_notice().is_some());
        state.poll(None);
        assert!(state.take_notice().is_none());
        send.send(Ok(snapshot(vec![]))).unwrap();
        state.poll(None);
        assert!(!state.busy() && state.worker_started.is_none() && !state.worker_timed_out);
        assert_eq!(state.status.as_ref().unwrap().available_slots, 1);
    }
    #[test]
    fn preparation_polling_requires_a_visible_accepted_intent_and_never_overlaps_a_request() {
        use uu_core::virtual_display::preparation::Phase;
        let mut state = State {
            open: true,
            preparation: Some(preparation(Phase::WaitingForIdle, false)),
            next_preparation_check: Some(Instant::now() - Duration::from_secs(1)),
            ..Default::default()
        };
        assert!(
            !state.preparation_refresh_due(Instant::now()),
            "a read-only busy state is not an accepted request"
        );
        state.preparation.as_mut().unwrap().queued = true;
        assert!(state.preparation_refresh_due(Instant::now()));
        state.pending = Some((7, Instant::now()));
        assert!(!state.preparation_refresh_due(Instant::now()));
        state.pending = None;
        state.open = false;
        assert!(!state.preparation_refresh_due(Instant::now()));
        state.open = true;
        state.preparation.as_mut().unwrap().phase = Phase::RecoveryPending;
        assert!(state.preparation_refresh_due(Instant::now()),"an explicitly queued recovery only polls status");
        state.preparation.as_mut().unwrap().queued=false;
        assert!(
            !state.preparation_refresh_due(Instant::now()),
            "recovery is explicit, never a polling side effect"
        );
    }
    #[test]
    fn background_setup_is_an_intent_and_keeps_foreground_lease_ownership() {
        let display = display();
        let mut state = State {
            open: true,
            local_owner: Some(LocalOwner::Foreground),
            ..Default::default()
        };
        state.foreground_displays.insert(display.id);
        state.request_background_setup();
        assert!(!state.open && state.worker.is_none() && state.owns_foreground_displays());
        assert!(state.take_background_setup_request());
        assert!(!state.take_background_setup_request());
        state.pending = Some((9, Instant::now()));
        state.request_background_setup();
        assert!(
            !state.take_background_setup_request(),
            "submitted work keeps its current owner"
        );
    }
    #[test]
    fn provider_failure_is_kept_in_details_without_becoming_the_main_notice() {
        use uu_core::virtual_display::preparation::Phase;
        let raw = "generated_backend_failure_012345";
        let mut prep = preparation(Phase::Failed, false);
        prep.error = Some(raw.into());
        let error = local_error(&uu_core::virtual_display::Error::Preparation(prep.clone()).into());
        assert!(!error.message.contains(raw));
        assert!(error.details.contains(raw));
        assert_eq!(error.preparation, Some(prep));
    }
    #[test]
    fn background_response_errors_require_that_same_owners_snapshot_before_another_mutation() {
        use uu_core::virtual_display::preparation::Phase;
        let mut state = State {
            local_owner: Some(LocalOwner::Background),
            ..Default::default()
        };
        state.receive(snapshot(vec![]), Some(LocalOwner::Background));
        state.preparation = Some(preparation(Phase::Ready, false));
        state.receive(
            Response::Error {
                message: "generated background recovery is pending".into(),
            },
            Some(LocalOwner::Background),
        );
        assert!(
            state.local_mutations_blocked()
                && state.status.is_none()
                && state.preparation.is_none()
        );
        assert!(state.details.contains("generated background recovery"));
        assert_eq!(state.notice, "generated background recovery is pending");
        let ctx = egui::Context::default();
        for request in [
            LocalRequest::Prepare,
            Request::Create {
                spec: Spec::default(),
            }
            .into(),
        ] {
            state.local(&ctx, request);
            assert!(state.worker.is_none());
        }
        state.receive(snapshot(vec![]), Some(LocalOwner::Foreground));
        assert!(
            state.local_mutations_blocked(),
            "another host's inventory cannot settle this operation"
        );
        state.receive(snapshot(vec![]), Some(LocalOwner::Background));
        assert!(!state.local_mutations_blocked());
    }
    #[test]
    fn opening_before_management_is_ready_waits_without_a_sticky_driver_error() {
        let mut state=State::default();let client=Client::default();
        state.open_remote(&client);
        assert!(state.open && state.pending.is_none());
        assert!(state.next_inventory_check.is_some());
        assert!(!state.remote_inventory_uncertain);
        assert!(state.feedback.current(&Scope::VirtualDisplays).is_none());
    }
    #[test]
    fn remote_errors_invalidate_old_ready_inventory_until_one_read_only_refresh_confirms_it() {
        use uu_core::virtual_display::preparation::Phase;
        let mut state = State::default();
        state.receive(snapshot(vec![]), None);
        state.preparation = Some(preparation(Phase::Ready, false));
        state.receive(
            Response::Error {
                message: "generated host recovery is pending".into(),
            },
            None,
        );
        assert!(
            state.remote_inventory_uncertain
                && state.status.is_none()
                && state.preparation.is_none()
        );
        state.remote(
            &Client::default(),
            Request::Create {
                spec: Spec::default(),
            },
        );
        assert!(
            state.pending.is_none(),
            "old capacity never admits a new mutation after an error"
        );
        assert!(state.take_remote_refresh_request());
        assert!(!state.take_remote_refresh_request());
        state.receive(
            Response::Error {
                message: "generated inspect failure".into(),
            },
            None,
        );
        assert!(
            !state.take_remote_refresh_request(),
            "a failed Inspect must not create a retry loop"
        );
        state.receive(snapshot(vec![]), None);
        assert!(!state.remote_inventory_uncertain);
    }
    #[test]
    fn virtual_view_startup_waits_for_management_and_never_replays_submitted_creation() {
        let mut state = State::default();
        let spec = Spec {
            width: 2560,
            ..Default::default()
        };
        state.prepare_startup(spec);
        state.take_notice();
        state.poll(None);
        assert!(matches!(state.startup, Some(Startup::Waiting(_))));
        assert!(state.pending.is_none());
        // SDP owns the sole preparation request. A UI timeout cannot replay it
        // through the later management channel or discard a late reply.
        state.startup = Some(Startup::Waiting(
            Instant::now()
                - uu_core::native_virtual_display::OPERATION_TIMEOUT
                - Duration::from_secs(1),
        ));
        state.poll(None);
        state.poll(None);
        assert!(state.pending.is_none() && state.initial_timed_out);
        assert!(matches!(state.startup, Some(Startup::Waiting(_))));
        let mut created = display();
        created.owner = Owner::Session(uuid::Uuid::new_v4());
        state.receive(Response::Created { display: created }, None);
        assert!(matches!(state.startup, Some(Startup::Finished)));
        state.source.as_mut().unwrap().1 = Instant::now() - Duration::from_secs(13);
        state.poll(None);
        assert!(
            state.source.is_some(),
            "late exact catalogs can still bind this owned source"
        );
        state.take_notice();
        state.poll(None);
        assert!(state.take_notice().is_none());
        state.reset_remote();
        assert!(state.startup.is_none() && state.source.is_none());
        state.prepare_startup(spec);
        assert!(
            matches!(state.startup, Some(Startup::Waiting(_))),
            "only a new controller admits a new startup"
        );
    }
    #[test]
    fn unconfirmed_remote_work_blocks_retries_until_reset_and_new_connections_drop_old_selection() {
        let mut state = State::default();
        state.pending = Some((
            1,
            Instant::now()
                - uu_core::native_virtual_display::OPERATION_TIMEOUT
                - Duration::from_secs(1),
        ));
        state.poll(None);
        assert_eq!(state.pending.map(|pending| pending.0), Some(1));
        assert!(state.busy() && state.pending_timed_out);
        assert!(!state.notice.is_empty());
        assert!(state.take_notice().is_some());
        state.poll(None);
        assert!(
            state.take_notice().is_none(),
            "timeout is reported once while awaiting the same operation"
        );
        state.open = true;
        state.pending = Some((2, Instant::now()));
        state.source = Some(("generated old source".into(), Instant::now()));
        state.spec.width = 2560;
        state.reset_remote();
        assert!(!state.open);
        assert!(state.pending.is_none() && state.source.is_none());
        assert!(!state.pending_timed_out);
        assert!(state.displays.is_empty() && state.status.is_none());
        assert_eq!(state.spec.width, 2560);
    }
    #[test]
    fn a_busy_local_operation_cannot_be_rebound_to_another_host_process() {
        let (send, receive) = mpsc::channel::<Result<Response, LocalFailure>>();
        let mut state = State {
            local_owner: Some(LocalOwner::Background),
            worker: Some(receive),
            ..Default::default()
        };
        state.open_local(&egui::Context::default(), LocalOwner::Foreground);
        assert_eq!(state.local_owner, Some(LocalOwner::Background));
        drop(send);
        state.poll(None);
        assert!(state.worker.is_none());
    }

    #[test]
    fn tray_entry_uses_the_service_on_windows_and_defers_io_until_rendering() {
        let mut state = State::default();
        state.open_local_selector();
        #[cfg(windows)] {
            assert!(state.open && !state.local_selector);
            assert_eq!(state.local_owner,Some(LocalOwner::Background));
            assert!(state.local_initial_refresh);
            assert!(state.worker.is_none(),"the callback selects the one service without doing IPC on the UI callback");
        }
        #[cfg(not(windows))] {
        assert!(state.open && !state.local_selector);
        assert_eq!(state.local_owner, Some(LocalOwner::Foreground));
        assert!(state.local_initial_refresh);
        assert!(!state.busy());
        assert!(
            state.worker.is_none(),
            "the tray callback selects the foreground manager without doing IPC"
        );
        }
    }

    fn display() -> Display {
        Display {
            id: uu_core::virtual_display::LeaseId(uuid::Uuid::new_v4()),
            owner: Owner::Manual,
            spec: Spec::default(),
            actual: None,
            name: "Generated virtual display".into(),
            source: "generated-source".into(),
            active: true,
            detached: false,
            persistent:false,enabled:true,restore_layout:true,
            cleanup_pending: false,
            last_error: None,
            replaced_display: None,
        }
    }
    fn snapshot(displays: Vec<Display>) -> Response {
        Response::Snapshot {
            status: Status {
                supported: true,
                driver_present: true,
                available_slots: 1,
                leased: displays.len(),
                allocated: displays.len(),
                keep_after_stream:false,limit:uu_core::virtual_display::DEFAULT_DISPLAY_LIMIT,supports_lifetimes:true,supports_configuration:true,supports_catalog:true,on_demand:false,supports_replace:false,
                explanation: String::new(),
                install_url: String::new(),
                preparation: None,
            },
            displays,
            slots: vec![],
        }
    }
    #[test]
    fn embedded_service_manager_has_no_owner_selector_and_lists_displays() {
        let mut display = display();
        display.persistent = true;
        display.name = "Generated desk".into();
        let mut state = State {
            open: true,
            local_owner: Some(LocalOwner::Background),
            ..Default::default()
        };
        state.receive(snapshot(vec![display]), Some(LocalOwner::Background));
        let ctx = egui::Context::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900., 1000.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    state.show_background_inline(ui);
                });
            },
        );
        fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().into()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, texts);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for shape in output.shapes {
            collect(&shape.shape, &mut texts);
        }
        assert!(texts.iter().any(|text| text == "＋"));
        assert!(!texts.iter().any(|text| text == "虚拟显示器上限"||text=="创建设置"));
        assert!(texts.iter().any(|text| text.contains("Generated desk")));
        assert!(!texts.iter().any(|text| text == "选择管理对象"));
        assert!(!texts.iter().any(|text| text.starts_with("管理对象：")));
    }
    #[test]
    fn inventory_refresh_preserves_each_display_draft_and_confirms_only_the_saved_one() {
        let first=display();let second=display();
        let mut state=State{local_owner:Some(LocalOwner::Background),..Default::default()};
        state.receive(snapshot(vec![first.clone(),second.clone()]),Some(LocalOwner::Background));
        for (item,name) in [(&first,"First edit"),(&second,"Second edit")] {
            state.editors.insert(item.id,DisplayEditor{name:name.into(),..DisplayEditor::from(item)});
        }
        state.limit_draft=Some(5);
        state.receive(snapshot(vec![first.clone(),second.clone()]),Some(LocalOwner::Background));
        assert_eq!(state.editors.len(),2);
        assert_eq!(state.limit_draft,Some(5));
        let mut applied=first.clone();applied.name="First edit".into();
        state.submitted_editor=Some(first.id);
        state.receive(snapshot(vec![applied,second.clone()]),Some(LocalOwner::Background));
        assert!(!state.editors.contains_key(&first.id));
        assert_eq!(state.editors[&second.id].name,"Second edit");
        let created=display();
        state.receive(Response::Created{display:created.clone()},Some(LocalOwner::Background));
        assert!(state.next_inventory_check.is_some_and(|at|at<=Instant::now()),"creation schedules a read-only inventory refresh");
        state.receive(Response::Removed{id:second.id,restored_source:None},Some(LocalOwner::Background));
        assert!(!state.editors.contains_key(&second.id));
        assert!(state.next_inventory_check.is_some_and(|at|at<=Instant::now()),"deletion updates capacity automatically");
    }
    fn inventory_frame(state:&mut State,ctx:&egui::Context,events:Vec<egui::Event>,width:f32)->Vec<(String,egui::Rect)> {
        inventory_frame_output(state,ctx,events,width,None).0
    }
    fn inventory_frame_output(state:&mut State,ctx:&egui::Context,events:Vec<egui::Event>,width:f32,remote:Option<&Client>)->(Vec<(String,egui::Rect)>,String) {
        let output=ctx.run(egui::RawInput{screen_rect:Some(egui::Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(width,1200.))),events,..Default::default()},|ctx| {
            egui::CentralPanel::default().show(ctx,|ui| {
                let right=ui.max_rect().right();
                if remote.is_some() { state.contents(ui,ctx,remote,false); } else { state.show_background_inline(ui); }
                assert!(ui.min_rect().right()<=right+1.,"horizontal properties stay inside the page viewport");
            });
        });
        fn collect(shape:&egui::Shape,texts:&mut Vec<(String,egui::Rect)>) {
            match shape {
                egui::Shape::Text(text)=>texts.push((text.galley.text().into(),text.galley.rect.translate(text.pos.to_vec2()))),
                egui::Shape::Vec(shapes)=>for shape in shapes {collect(shape,texts);},
                _=>{},
            }
        }
        let mut texts=Vec::new();for shape in output.shapes {collect(&shape.shape,&mut texts);}(texts,output.platform_output.copied_text)
    }
    #[test]
    fn manager_only_lists_owned_displays_even_when_external_virtual_outputs_exist() {
        let mut state=State::generated_preview();
        state.slots.push(Slot{id:"external-fixture".into(),name:"External fixture display".into(),source:"external-source".into(),active:true,leased:false,actual:Some(Spec::default())});
        let ctx=egui::Context::default();
        let texts=inventory_frame(&mut state,&ctx,vec![],1280.);
        assert!(!texts.iter().any(|(text,_)|text=="External fixture display"||text==uu_i18n::text("系统现有的虚拟显示器")||text==uu_i18n::text("停用现有虚拟屏…")));
        assert!(!texts.iter().any(|(text, _)| text == uu_i18n::text("匹配本地屏幕")), "local management has no remote shortcut");
        assert_eq!(state.displays.len(),2);
        let remote = Client::default();
        state.local_owner = None;
        let shortcut = uu_i18n::text("匹配本地屏幕");
        let remote_rows = inventory_frame_output(&mut state, &ctx, vec![], 1280., Some(&remote)).0;
        assert_eq!(remote_rows.iter().filter(|(label, _)| label == shortcut).count(), 2);
        state.displays.clear();
        let only_external = inventory_frame_output(&mut state, &ctx, vec![], 1280., Some(&remote)).0;
        assert!(!only_external.iter().any(|(label, _)| label == shortcut), "a system slot without an Eclipse definition has no action");
    }

    #[test]
    fn one_click_matches_remote_mode_only_for_a_clean_editable_definition() {
        use uu_core::client_settings::LocalDisplay;
        let mut original = DisplayEditor::from(&display());
        original.name = "Saved display name".into();
        original.spec = Spec { width: 1920, height: 1080, refresh_millihz: 60_000, hdr: true };
        let mode = LocalDisplay { size: Some([2560, 1440]), refresh_millihz: Some(59_940) };
        let expected = Spec { width: 2560, height: 1440, refresh_millihz: 59_940, hdr: true };
        let same = LocalDisplay { size: Some([1920, 1080]), refresh_millihz: Some(60_000) };
        let unknown_size = LocalDisplay { size: None, ..mode };
        let unknown_rate = LocalDisplay { refresh_millihz: None, ..mode };
        for (hint, fresh, dirty, can_save, expected_edit) in [
            (mode, mode, false, true, Some(expected)),
            (mode, mode, true, true, None),
            (mode, mode, false, false, None),
            (unknown_size, mode, false, true, None),
            (unknown_rate, mode, false, true, None),
            (same, same, false, true, None),
            (mode, unknown_rate, false, true, None),
            (mode, same, false, true, None),
            (mode, LocalDisplay { size: Some([1440, 2560]), ..mode }, false, true,
                Some(Spec { width: 1440, height: 2560, ..expected })),
        ] {
            let ctx = egui::Context::default();
            let mut edits = Vec::new();
            let viewport = ctx.viewport_id();
            ctx.data_mut(|data| data.insert_temp(egui::Id::new(("test-local-display", viewport)), fresh));
            let mut frame = |events| {
                let output = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if let Ok(Some(edit)) = match_local_screen(ui, &original, hint, dirty, can_save) {
                            edits.push(edit);
                        }
                    });
                });
                output.shapes.into_iter().find_map(|shape| match shape.shape {
                    egui::Shape::Text(t) if t.galley.text() == uu_i18n::text("匹配本地屏幕") =>
                        Some(t.galley.rect.translate(t.pos.to_vec2()).center()),
                    _ => None,
                }).expect("remote shortcut remains visible even when disabled")
            };
            let point = frame(vec![]);
            let button = |pressed| egui::Event::PointerButton {
                pos: point, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
            };
            frame(vec![egui::Event::PointerMoved(point), button(true)]);
            frame(vec![button(false)]);
            frame(vec![]);
            assert_eq!(edits.len(), usize::from(expected_edit.is_some()));
            if let Some(target) = expected_edit {
                assert_eq!(edits[0].id, original.id);
                assert_eq!(edits[0].name, original.name);
                assert_eq!(edits[0].spec, target);
            }
        }
    }
    #[test]
    fn copy_details_contains_the_retained_error_after_refresh() {
        let mut state=State{open:true,local_owner:Some(LocalOwner::Background),details:"Generated precise driver failure".into(),..Default::default()};
        let ctx=egui::Context::default();
        let texts=inventory_frame(&mut state,&ctx,vec![],1280.);
        let point=texts.iter().find(|(text,_)|text=="复制详情").unwrap().1.center();
        let button=|pressed|egui::Event::PointerButton{pos:point,button:egui::PointerButton::Primary,pressed,modifiers:egui::Modifiers::NONE};
        inventory_frame(&mut state,&ctx,vec![egui::Event::PointerMoved(point),button(true)],1280.);
        let (_,copied)=inventory_frame_output(&mut state,&ctx,vec![button(false)],1280.,None);
        assert_eq!(copied,"Generated precise driver failure");
    }
    #[test]
    fn inventory_refresh_keeps_operation_errors_and_page_geometry() {
        let mut state=State{open:true,local_owner:Some(LocalOwner::Background),..Default::default()};
        state.receive(snapshot(vec![display()]),Some(LocalOwner::Background));
        state.message(Kind::Error, "Generated operation failed".into());
        state.details="Generated exact driver failure".into();
        let ctx=egui::Context::default();
        let before=inventory_frame(&mut state,&ctx,vec![],1280.);
        let (send,receive)=mpsc::channel();
        state.worker=Some(receive);state.worker_owner=Some(LocalOwner::Background);state.inspect_inflight=true;
        let during=inventory_frame(&mut state,&ctx,vec![],1280.);
        send.send(Ok(snapshot(vec![display()]))).unwrap();
        state.poll(None);
        let after=inventory_frame(&mut state,&ctx,vec![],1280.);
        assert_eq!(state.notice,"Generated operation failed");
        assert_eq!(state.details,"Generated exact driver failure");
        for label in ["Generated operation failed","＋","诊断详情"] {
            let rect=|texts:&Vec<(String,egui::Rect)>|texts.iter().find(|(s,_)|s==label).unwrap().1;
            assert_eq!(rect(&before),rect(&during),"refresh changed {label}");
            assert_eq!(rect(&before),rect(&after),"readback changed {label}");
        }
    }
    #[test]
    fn success_expires_across_inventory_refresh_without_clearing_a_newer_stream_notice() {
        let mut state=State{local_owner:Some(LocalOwner::Background),..Default::default()};
        state.receive(Response::Removed{id:display().id,restored_source:None},Some(LocalOwner::Background));
        let mut stream_notice=String::new();
        state.forward_notice(&mut stream_notice);
        assert_eq!(stream_notice,uu_i18n::text("虚拟副屏已移除"));
        state.inspect_inflight=true;
        state.receive(snapshot(vec![]),Some(LocalOwner::Background));
        state.expire_notice(Instant::now()+Duration::from_secs(3));
        state.forward_notice(&mut stream_notice);
        assert!(state.notice.is_empty() && stream_notice.is_empty());

        state.message(Kind::Success,"Created fixture".into());
        state.forward_notice(&mut stream_notice);
        stream_notice="New connection failure".into();
        state.expire_notice(Instant::now()+Duration::from_secs(3));
        state.forward_notice(&mut stream_notice);
        assert_eq!(stream_notice,"New connection failure");

        for kind in [Kind::Error,Kind::Progress] {
            state.message(kind,"Unconfirmed operation".into());
            state.expire_notice(Instant::now()+Duration::from_secs(120));
            assert_eq!(state.notice,"Unconfirmed operation");
            assert!(state.feedback.current(&Scope::VirtualDisplays).is_some());
        }
    }
    #[test]
    fn explicit_action_waits_for_inventory_read_without_losing_the_request() {
        let mut state=State{local_owner:Some(LocalOwner::Background),..Default::default()};
        let (_send,receive)=mpsc::channel();state.worker=Some(receive);state.inspect_inflight=true;
        state.local(&egui::Context::default(),Request::Create{spec:Spec::default()}.into());
        assert!(matches!(state.deferred_request,Some(LocalRequest::Manage{request:Request::Create{..}})));
        state.reset_remote();
        assert!(state.deferred_request.is_none(),"an action cannot follow a reset to another owner");
    }
    #[test]
    fn display_properties_are_visible_and_remain_editable_during_read_only_refresh() {
        for width in [360.,1280.] {
            let first=display();let mut second=display();second.name="Second generated screen".into();second.persistent=true;
            let mut state=State{local_owner:Some(LocalOwner::Background),..Default::default()};
            state.receive(snapshot(vec![first.clone(),second]),Some(LocalOwner::Background));
            // Keep a synthetic Inspect in flight. UI edits must still work;
            // no test action may reach the real local management service.
            let (_send,receive)=mpsc::channel();state.worker=Some(receive);state.inspect_inflight=true;
            let ctx=egui::Context::default();
            let texts=inventory_frame(&mut state,&ctx,vec![],width);
            let rows_start=texts.iter().find(|(text,_)|text=="虚拟显示器").unwrap().1.bottom();
            let rows:Vec<_>=texts.iter().filter(|(_,rect)|rect.center().y>rows_start).collect();
            let labels=["名称","分辨率","刷新率","HDR","启用","禁用","删除"];
            if width>=1000. {
                for label in labels {
                    assert_eq!(rows.iter().filter(|(text,_)|text==label).count(),2,"{label} at {width}: {texts:?}");
                }
                for row in 0..2 {
                    let centers:Vec<_>=labels.iter().map(|label|rows.iter().filter(|(text,_)|text==label).nth(row).unwrap().1.center().y).collect();
                    let top=centers.iter().copied().fold(f32::INFINITY,f32::min);
                    let bottom=centers.iter().copied().fold(f32::NEG_INFINITY,f32::max);
                    assert!(bottom-top<10.,"one horizontal property row per display: {centers:?}");
                }
            }
            assert!(!texts.iter().any(|(text,_)|text=="虚拟显示器上限"||text=="创建设置"));
            for label in ["名称", "分辨率", "刷新率", "HDR", "保存", "启用", "禁用", "删除", "恢复上次布局"] {
                let visible = rows.iter().filter(|(text, rect)| text == label && rect.right() <= width).count();
                assert_eq!(visible, 2, "{label} must be visible at {width} without horizontal scrolling");
            }
            assert!(!texts.iter().any(|(text,_)|text=="编辑"));
            let point=texts.iter().find(|(text,_)|text==&first.name).unwrap().1.center();
            let button=|pressed|egui::Event::PointerButton{pos:point,button:egui::PointerButton::Primary,pressed,modifiers:egui::Modifiers::NONE};
            inventory_frame(&mut state,&ctx,vec![egui::Event::PointerMoved(point),button(true)],width);
            inventory_frame(&mut state,&ctx,vec![button(false)],width);
            inventory_frame(&mut state,&ctx,vec![egui::Event::Key{key:egui::Key::A,physical_key:Some(egui::Key::A),pressed:true,repeat:false,modifiers:egui::Modifiers{ctrl:true,command:true,..Default::default()}},egui::Event::Text("Edited during refresh".into())],width);
            assert_eq!(state.editors[&first.id].name,"Edited during refresh");
        }
    }
    #[test]
    fn changing_management_owner_clears_visible_inventory_but_preserves_foreground_ownership() {
        let foreground = display();
        let background = display();
        let mut state = State::default();
        assert!(state.select_local_owner(LocalOwner::Foreground));
        state.receive(
            snapshot(vec![foreground.clone()]),
            Some(LocalOwner::Foreground),
        );
        assert!(state.owns_foreground_displays());
        assert!(state.select_local_owner(LocalOwner::Background));
        assert!(state.status.is_none() && state.displays.is_empty() && state.slots.is_empty());
        state.receive(
            snapshot(vec![background.clone()]),
            Some(LocalOwner::Background),
        );
        assert_eq!(state.displays, vec![background]);
        state.receive(
            Response::Removed { id: foreground.id, restored_source: None },
            Some(LocalOwner::Background),
        );
        assert!(
            state.owns_foreground_displays(),
            "a background reply cannot release a foreground lease"
        );
        state.receive(
            Response::Removed { id: foreground.id, restored_source: None },
            Some(LocalOwner::Foreground),
        );
        assert!(!state.owns_foreground_displays());
    }
    #[test]
    fn display_editor_is_owner_scoped_and_keeps_failed_drafts() {
        let generated=display();
        let draft=DisplayEditor{id:generated.id,name:"Generated desk".into(),spec:generated.spec};
        let mut state=State{local_owner:Some(LocalOwner::Foreground),editors:BTreeMap::from([(generated.id,draft)]),submitted_editor:Some(generated.id),..Default::default()};
        assert!(state.select_local_owner(LocalOwner::Background));
        assert!(state.editors.is_empty()&&state.submitted_editor.is_none(),"switching management ownership discards a stale draft");
        state.local_owner=Some(LocalOwner::Foreground);
        state.editors.insert(generated.id,DisplayEditor{id:generated.id,name:"Generated desk".into(),spec:generated.spec});state.submitted_editor=Some(generated.id);
        state.receive(Response::Error{message:"generated failure".into()},Some(LocalOwner::Foreground));
        assert!(state.editors.contains_key(&generated.id)&&state.submitted_editor.is_none(),"a failed save keeps the draft for correction");
        let mut edited=generated.clone();edited.name="Generated desk".into();
        state.submitted_editor=Some(generated.id);
        state.receive(snapshot(vec![edited]),Some(LocalOwner::Foreground));
        assert!(state.editors.is_empty(),"a matching authoritative snapshot acknowledges the saved editor");
    }
    #[test]
    fn closed_local_window_finishes_its_operation_and_controller_reset_keeps_only_lease_bookkeeping(
    ) {
        let foreground = display();
        let (send, receive) = mpsc::channel();
        let mut state = State {
            open: true,
            local_owner: Some(LocalOwner::Foreground),
            worker: Some(receive),
            worker_owner: Some(LocalOwner::Foreground),
            ..Default::default()
        };
        state.open = false;
        assert!(!state.select_local_owner(LocalOwner::Background));
        state.reset_remote();
        send.send(Ok(Response::Created {
            display: foreground.clone(),
        }))
        .unwrap();
        state.poll(None);
        assert!(
            state.owns_foreground_displays(),
            "late success still keeps the launcher cleanup/tray entry alive"
        );
        assert!(state.displays.is_empty() && state.status.is_none() && state.source.is_none());
        assert!(state.notice.is_empty());
        let (send, receive) = mpsc::channel();
        state.worker = Some(receive);
        state.worker_owner = Some(LocalOwner::Foreground);
        send.send(Err(local_error(&anyhow::anyhow!("old owner error"))))
            .unwrap();
        state.poll(None);
        assert!(
            state.notice.is_empty(),
            "a previous local scope cannot overwrite the remote notice"
        );
        let (send, receive) = mpsc::channel();
        state.worker = Some(receive);
        state.worker_owner = Some(LocalOwner::Foreground);
        drop(send);
        state.poll(None);
        assert!(
            state.notice.is_empty(),
            "an old worker disconnect cannot overwrite the remote notice"
        );
    }
    #[test]
    fn submitted_unknown_requires_a_successful_inspect_of_that_same_owner_before_mutating_again() {
        let (send, receive) = mpsc::channel();
        let mut state = State {
            local_owner: Some(LocalOwner::Foreground),
            worker: Some(receive),
            worker_owner: Some(LocalOwner::Foreground),
            ..Default::default()
        };
        let error = anyhow::Error::new(uu_core::service_admin::SubmittedUnknown(
            "generated lost reply".into(),
        ))
        .context("generated transport context");
        send.send(Err(local_error(&error))).unwrap();
        state.poll(None);
        assert!(
            !state.busy(),
            "Inspect must remain usable after an unknown result"
        );
        assert!(state.local_mutations_blocked());
        let ctx = egui::Context::default();
        for request in [
            Request::Create {
                spec: Spec::default(),
            },
            Request::Remove { id: display().id },
        ] {
            state.local(&ctx, request.into());
            assert!(state.worker.is_none());
        }
        state.local(
            &ctx,
            LocalRequest::PrepareSlot {
                id: "generated-slot".into(),
            },
        );
        assert!(state.worker.is_none());
        assert!(state.select_local_owner(LocalOwner::Background));
        assert!(
            !state.local_mutations_blocked(),
            "other owners have independent mutation gates"
        );
        state.receive(snapshot(vec![]), Some(LocalOwner::Background));
        assert!(state.select_local_owner(LocalOwner::Foreground));
        assert!(
            state.local_mutations_blocked(),
            "an unrelated owner's Inspect cannot confirm the previous operation"
        );
        state.receive(
            Response::Error {
                message: "inspection failed".into(),
            },
            Some(LocalOwner::Foreground),
        );
        assert!(state.local_mutations_blocked());
        state.reset_remote();
        assert!(state.select_local_owner(LocalOwner::Foreground));
        assert!(
            state.local_mutations_blocked(),
            "closing or resetting UI cannot forget an unconfirmed local operation"
        );
        state.receive(snapshot(vec![]), Some(LocalOwner::Foreground));
        assert!(!state.local_mutations_blocked());
    }
    #[test]
    fn failed_foreground_create_with_pending_cleanup_keeps_its_tray_and_shutdown_ownership() {
        let id = display().id;
        let (send, receive) = mpsc::channel();
        let mut state = State {
            local_owner: Some(LocalOwner::Foreground),
            worker: Some(receive),
            worker_owner: Some(LocalOwner::Foreground),
            ..Default::default()
        };
        let error = anyhow::Error::new(uu_core::virtual_display::Error::CleanupPending {
            id,
            message: "generated rollback failure".into(),
        });
        send.send(Err(local_error(&error))).unwrap();
        state.reset_remote();
        state.poll(None);
        assert!(
            state.owns_foreground_displays(),
            "a failed Create can still own a target that needs cleanup"
        );
        assert!(state.foreground_displays.contains(&id));
        assert!(state.select_local_owner(LocalOwner::Foreground));
        state.receive(snapshot(vec![]), Some(LocalOwner::Foreground));
        assert!(!state.owns_foreground_displays());
    }
}

#[derive(Default)]
pub struct BackgroundHost {
    running: bool,
    next: Option<Instant>,
    worker: Option<mpsc::Receiver<bool>>,
}
impl BackgroundHost {
    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        if let Some(receiver) = &self.worker {
            match receiver.try_recv() {
                Ok(running) => {
                    self.running = running;
                    self.worker = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.running = false;
                    self.worker = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        #[cfg(windows)]
        if self.worker.is_none() && self.next.is_none_or(|at| Instant::now() >= at) {
            self.next = Some(Instant::now() + Duration::from_secs(5));
            let (send, receive) = mpsc::channel();
            self.worker = Some(receive);
            let context = ctx.clone();
            std::thread::spawn(move || {
                let running = uu_core::service_admin::windows::status().is_ok_and(|state| {
                    state == windows_sys::Win32::System::Services::SERVICE_RUNNING
                });
                let _ = send.send(running);
                context.request_repaint();
            });
        }
        if self.worker.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if let Some(next) = self.next {
            // An idle launcher still needs to discover an independently
            // started/stopped service so its tray entry follows the host.
            ctx.request_repaint_after(next.saturating_duration_since(Instant::now()));
        }
        self.running
    }
}

pub(super) fn local_request(request: LocalRequest, owner: LocalOwner) -> anyhow::Result<Response> {
    #[cfg(not(windows))]
    {
        let _ = owner;
        return uu_core::native_virtual_display::execute_local_owner(request);
    }
    #[cfg(windows)]
    {
        if matches!(&request, LocalRequest::Prepare) {
            super::virtual_display_install::install()?;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        use anyhow::Context as _;
        match runtime
            .block_on(uu_core::service_admin::windows::request_owner(
                uu_core::service_admin::Request::VirtualDisplay { request },
            ))
            .context(uu_i18n::text("无法读取后台虚拟副屏管理响应"))?
        {
            uu_core::service_admin::Response::VirtualDisplay { response } => Ok(response),
            uu_core::service_admin::Response::Error { message } => anyhow::bail!(message),
            _ => anyhow::bail!(
                "{}",
                uu_i18n::text("后台返回了不匹配的管理响应，请在管理员窗口查看运行版本")
            ),
        }
    }
}

impl crate::App {
    pub(super) fn remove_remote_virtual_display(&mut self,id:uu_core::virtual_display::LeaseId) {
        if let Some(handle)=self.controller.as_ref() {
            self.virtual_display.open=true;
            self.virtual_display.remote(&handle.stats.virtual_displays,Request::Remove{id});
        }
    }
    pub(super) fn manage_remote_virtual_displays(&mut self) {
        self.release_all_keys();
        self.stream_menu.open = false;
        if let Some(handle) = self.controller.as_ref() {
            self.virtual_display
                .open_remote(&handle.stats.virtual_displays);
        }
    }
    pub(super) fn create_remote_virtual_display(&mut self) {
        if self.virtual_display.remote_inventory_uncertain {
            self.virtual_display.open = true;
            self.displays.notice = uu_i18n::text("虚拟副屏操作未完成，请刷新确认当前状态。").into();
            return;
        }
        let Some(handle)=self.controller.as_ref() else{return;};
        if let Some(message)=handle.stats.virtual_displays.availability().message() {
            self.displays.notice=message.into();return;
        }
        if !handle.stats.native_displays.initial_supported() {
            self.displays.notice=uu_i18n::text("远端暂不支持在新标签中连接虚拟显示器，请更新远端后台。").into();return;
        }
        self.release_all_keys();
        self.stream_menu.open = false;
        self.virtual_display.open = false;
        if let Some(tabs) = &self.workspace_tabs {
            tabs.actions
                .borrow_mut()
                .push(if self.virtual_display.new_is_persistent(){crate::stream_workspace::Action::CreatePersistentDisplayWithSpec {session:tabs.active,spec:self.virtual_display.spec()}}
                    else{crate::stream_workspace::Action::CreateDisplayWithSpec {session:tabs.active,spec:self.virtual_display.spec()}});
            return;
        }
        // The uncommon standalone entry uses the same launch ownership rule.
        if let Some(origin) = self.stream_target.as_ref() {
            let target = crate::sessions::StreamTarget {
                connection: crate::sessions::ConnectionTarget::NativeVirtual {
                    connection: Box::new(origin.connection.base().clone()),
                    virtual_display: crate::sessions::VirtualDisplayTarget{persistent:self.virtual_display.new_is_persistent(),..crate::sessions::VirtualDisplayTarget::new(self.virtual_display.spec())},
                },
                alias: origin.alias.clone(),
                view_only: origin.view_only,
            };
            let result = std::env::current_exe()
                .map_err(anyhow::Error::from)
                .and_then(|exe| {
                    self.sessions
                        .open(&exe, &target, self.platform.origin())
                        .map_err(anyhow::Error::from)
                });
            if let Err(error) = result {
                self.displays.notice = error.to_string();
            }
        }
    }
    pub(super) fn poll_virtual_display_state(&mut self) {
        if self.controller.closing() || self.exit_requested {
            return;
        }
        self.virtual_display.fixed_source =
            if self.virtual_display.open && self.is_fixed_display_view() {
                self.visible_remote_screens()
                    .selected()
                    .map(|screen| screen.display_name.clone())
            } else {
                None
            };
        let stats = self.controller.as_ref().map(|handle| handle.stats.clone());
        self.virtual_display.remote_create_supported = stats
            .as_ref()
            .is_some_and(|stats| stats.native_displays.initial_supported());
        if let Some(result) = stats
            .as_ref()
            .and_then(|stats| stats.native_displays.take_initial_result())
        {
            match result {
                Ok(reply) => {
                    if let Some(display) = reply.virtual_display {
                        self.virtual_display
                            .receive(Response::Created { display }, None);
                    }
                }
                Err(message) => self.virtual_display.startup_failed(message),
            }
        }
        self.virtual_display
            .poll(stats.as_ref().map(|stats| &stats.virtual_displays));
        if let Some((old_source, replacing)) = self.virtual_display.take_swap_begin() {
            if let Some(stats) = &stats {
                stats.native_displays.clear_exact_mode();
            }
            self.displays.begin_in_place_swap(old_source, replacing);
        }
        if let Some(target_source) = self.virtual_display.take_swap_target_source() {
            self.displays.expect_in_place_swap_source(target_source);
        }
        if self.virtual_display.take_swap_failed() {
            self.displays.cancel_in_place_swap();
        }
        if let Some((_,displays))=stats.as_ref().and_then(|stats|stats.virtual_displays.snapshot()) {
            if let Some(source)=self.fixed_display_target() {
                if let Some(display)=displays.iter().find(|display|display.source==source.source) {
                    self.displays.persistent_virtual=display.persistent;
                }
            }
        }
        if let Some((source, _)) = &self.virtual_display.source {
            let catalog = self.remote_screens();
            let mut matching = catalog
                .screens
                .iter()
                .filter(|screen| &screen.display_name == source);
            if let Some(screen) = matching.next().filter(|_| matching.next().is_none()) {
                let id = screen.id;
                let source = source.clone();
                self.virtual_display.source = None;
                if self.displays.awaiting_virtual() {
                    self.displays.persistent_virtual=self.virtual_display.displays.iter().find(|display|display.source==source).is_some_and(|display|display.persistent);
                    self.displays
                        .bind_created_virtual(crate::sessions::DisplayTarget { id, source });
                } else {
                    self.select_native_display(id);
                }
            }
        }
        if self.stream_target.is_some() {
            self.virtual_display.forward_notice(&mut self.displays.notice);
        }
    }
    pub(super) fn poll_virtual_displays(&mut self, ctx: &egui::Context) {
        self.virtual_display.feedback.tick(ctx);
        self.poll_virtual_display_state();
        let stats = self.controller.as_ref().map(|handle| handle.stats.clone());
        self.virtual_display
            .show(ctx, stats.as_ref().map(|stats| &stats.virtual_displays));
        if self.virtual_display.take_background_setup_request() {
            self.select_workspace_page(crate::workspace_ui::Page::Services);
        }
        if self.virtual_display.take_create_request() {
            self.create_remote_virtual_display();
        }
    }
}

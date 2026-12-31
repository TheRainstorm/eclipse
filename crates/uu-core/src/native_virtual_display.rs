//! Optional management channel for connection-owned virtual display leases.
//! The authenticated connection owns the lease across all media epochs. Driver
//! operations run on a worker and require the current manage_server grant.
use crate::{
    shared_host::SessionContext,
    virtual_display::{Display, LeaseId, Manager, Owner, SessionDisplayLifetime, Slot, Spec, Status},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::mpsc;
use webrtc::{
    data_channel::{
        data_channel_init::RTCDataChannelInit, data_channel_state::RTCDataChannelState,
        RTCDataChannel,
    },
    peer_connection::{sdp::session_description::RTCSessionDescription, RTCPeerConnection},
};

const ATTRIBUTE: &str = "a=x-eclipse-virtual-display:1";
const STATUS_ATTRIBUTE: &str = "a=x-eclipse-virtual-display-status:";
const LABEL: &str = "eclipse-virtual-display-v1";
const MAX_JSON: usize = 16 * 1024;
/// A UI notice deadline, not permission to cancel or repeat a submitted
/// topology change. Windows class installers cannot be cancelled safely.
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Inspect,
    Add,
    SetEnabled {id:LeaseId,enabled:bool},
    SetRestoreLayout {id:LeaseId,restore:bool},
    Create { spec: Spec },
    CreatePersistent { spec: Spec },
    SetLimit { limit:u16 },
    SetPersistent { id:LeaseId, persistent:bool },
    Configure { id:LeaseId, name:String, spec:Spec },
    Remove { id: LeaseId },
    ReplaceCurrent {
        spec: Spec,
        #[serde(default)]
        target_source: Option<String>,
    },
    RestoreReplaced { id: LeaseId },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalRequest {
    Manage { request: Request },
    /// Host-local administrator IPC only; remote Create has its own ManageServer check.
    Prepare,
    Recover,
    ReinstallDriver,
    PrepareSlot { id: String },
    CreateManual { spec:Spec, persistent:bool },
    SetLimit { limit:u16 },
    KeepAfterStream { keep:bool },
    ToggleKeepAfterStream,
    SetPersistent { id:LeaseId, persistent:bool },
    CloseAll,
    ResetDisplays,
}
impl From<Request> for LocalRequest {
    fn from(request: Request) -> Self {
        Self::Manage { request }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Snapshot {
        status: Status,
        displays: Vec<Display>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        slots: Vec<Slot>,
    },
    Created {
        display: Display,
    },
    Removed {
        id: LeaseId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restored_source: Option<String>,
    },
    Error {
        message: String,
    },
}
// Keep the wire envelope and existing local/remote visibility policy here;
// the manager owns collecting a consistent domain observation.
#[derive(Clone, Copy)]
enum SlotVisibility { All, Active, Hidden }
fn snapshot(manager: &Manager, visibility: SlotVisibility) -> Result<Response> {
    let crate::virtual_display::Inspection { status, displays, mut slots } = manager.inspect()?;
    match visibility {
        SlotVisibility::All => {},
        SlotVisibility::Active => slots.retain(|slot| slot.active),
        SlotVisibility::Hidden => slots.clear(),
    }
    Ok(Response::Snapshot { status, displays, slots })
}

pub fn error_message(error: &anyhow::Error) -> String {
    use crate::virtual_display::Error;
    match error.downcast_ref::<Error>() {
        Some(Error::Unsupported) => uu_i18n::text(if cfg!(target_os = "linux") {
            "当前 Linux 环境不支持虚拟显示器；请安装 Sway 并在 Sway 会话中运行，或在无物理显示器的机器上使用 Eclipse 无头桌面"
        } else {
            "虚拟显示器仅支持 Windows"
        }).into(),
        Some(Error::DriverMissing) => uu_i18n::text("源机尚未安装支持的签名虚拟显示器驱动").into(),
        Some(Error::Preparation(status))=>{
            let message=preparation_message(status);
            match &status.error {Some(details)=>format!("{message}\n{details}"),None=>message}
        },
        Some(Error::NoAvailableSlot) => {
            uu_i18n::text("无法连接此虚拟显示器，请检查主机驱动状态后重试").into()
        }
        Some(Error::Claimed) => uu_i18n::text("虚拟显示器由其它共享进程使用").into(),
        Some(Error::AdministratorRequired) => uu_i18n::text("启用虚拟显示器需要管理员权限，请在源机管理窗口准备虚拟显示器").into(),
        Some(Error::InvalidSpec) => uu_i18n::text("虚拟屏分辨率或刷新率无效").into(),
        Some(Error::WrongOwner) => uu_i18n::text("此虚拟屏属于其它连接或由源机手动创建").into(),
        Some(Error::SessionClosed | Error::HostClosing) => {
            uu_i18n::text("所属连接或共享进程已停止，不能再新建虚拟屏").into()
        }
        Some(Error::UnknownSlot) => {
            uu_i18n::text("该虚拟屏槽位已不可用或正在被使用，请刷新列表").into()
        }
        Some(Error::LastActiveOutput) => {
            uu_i18n::text("不能停用最后一个活动显示器，请先保留另一个桌面输出").into()
        }
        Some(Error::LimitReached{limit})=>uu_i18n::format!("最多保存 {limit} 条虚拟显示器配置；请先启用或删除已有配置"),
        _ => format!("{error:#}"),
    }
}
/// Localized state summary. Operation failures additionally retain their
/// provider error in `error_message`, including failed first-offer creation.
pub fn preparation_message(status:&crate::virtual_display::preparation::Status)->String {
    use crate::virtual_display::preparation::Phase;
    match status.phase {
        Phase::Unsupported=>uu_i18n::text("此电脑暂不支持虚拟副屏").into(),
        Phase::NeedsDriver=>uu_i18n::text("尚未安装创建所需的签名驱动；新建时由后台自动安装。").into(),
        Phase::NeedsCapacity=>uu_i18n::text("可用虚拟副屏数量不足，可在空闲时准备更多。").into(),
        Phase::NeedsElevation=>uu_i18n::text("请在源机打开后台准备虚拟副屏；首次安装时按系统提示授权。").into(),
        Phase::WaitingForIdle if status.queued=>uu_i18n::text("当前有连接或虚拟屏正在使用，准备已排队；空闲后会自动补充虚拟副屏。").into(),
        Phase::WaitingForIdle=>uu_i18n::text("当前有连接或虚拟屏正在使用，可登记准备并在空闲时补充。").into(),
        Phase::Preparing=>uu_i18n::text("正在准备虚拟副屏，请等待本次操作完成。").into(),
        Phase::Ready=>uu_i18n::text("虚拟副屏已就绪，可以创建。").into(),
        Phase::Failed=>uu_i18n::text("虚拟副屏准备未完成，请查看诊断详情后重试。").into(),
        Phase::RecoveryPending if status.queued=>uu_i18n::text("驱动修复已登记；请结束此主机的所有串流，空闲后处理一次未完成操作，不会重新安装驱动或新建屏幕。").into(),
        Phase::RecoveryPending if status.error.is_some()=>uu_i18n::text("未完成的驱动操作尚未修复；请查看诊断详情，处理原因后再点击修复。").into(),
        Phase::RecoveryPending=>uu_i18n::text("上次驱动安装或容量调整未完成，已暂停新建；请修复未完成的驱动操作。").into(),
    }
}
/// Local UI operation. An installed service must call this only after its OS
/// administrator IPC boundary; it is never the remote connection entry point.
pub fn execute_local_owner(request: LocalRequest) -> Result<Response> {
    let manager = Manager::shared();
    let request = match request {
        LocalRequest::Manage { request } => request,
        LocalRequest::Prepare => {
            match crate::virtual_display::prepare() {
                Ok(()) | Err(crate::virtual_display::Error::Preparation(_))=>{},
                Err(error)=>return Err(error.into()),
            }
            Request::Inspect
        }
        LocalRequest::Recover => {
            manager.recover_preparation()?;
            Request::Inspect
        }
        LocalRequest::ReinstallDriver => {
            manager.reinstall_driver()?;
            Request::Inspect
        }
        LocalRequest::PrepareSlot { id } => {
            manager.prepare_slot(&id)?;
            Request::Inspect
        }
        LocalRequest::CreateManual{spec,persistent}=>return Ok(Response::Created{display:manager.create_manual(spec,persistent)?}),
        LocalRequest::SetLimit{limit}=>{manager.set_limit_persisted(limit)?;Request::Inspect},
        LocalRequest::KeepAfterStream{keep}=>{manager.set_keep_after_stream(keep)?;Request::Inspect},
        LocalRequest::ToggleKeepAfterStream=>{manager.toggle_keep_after_stream()?;Request::Inspect},
        LocalRequest::SetPersistent{id,persistent}=>{manager.set_persistent(id,persistent)?;Request::Inspect},
        LocalRequest::CloseAll=>{manager.close_all()?;Request::Inspect},
        LocalRequest::ResetDisplays=>{manager.reset_displays()?;Request::Inspect},
    };
    Ok(match request {
        Request::Inspect => snapshot(&manager, SlotVisibility::All)?,
        Request::Add=>Response::Created{display:manager.add_display()?},
        Request::SetEnabled{id,enabled}=>{manager.set_enabled(id,enabled)?;snapshot(&manager, SlotVisibility::All)?},
        Request::SetRestoreLayout{id,restore}=>{manager.set_restore_layout(id,restore)?;snapshot(&manager, SlotVisibility::All)?},
        Request::Create { spec } => Response::Created {
            display: manager.create(Owner::Manual, spec)?,
        },
        Request::CreatePersistent { spec }=>Response::Created{display:manager.create_manual(spec,true)?},
        Request::SetLimit{limit}=>{
            manager.set_limit_persisted(limit)?;
            snapshot(&manager, SlotVisibility::All)?
        },
        Request::SetPersistent{id,persistent}=>{
            manager.set_persistent(id,persistent)?;
            snapshot(&manager, SlotVisibility::All)?
        },
        Request::Configure{id,name,spec}=>{
            manager.configure_display(id,name,spec)?;
            snapshot(&manager, SlotVisibility::All)?
        },
        Request::Remove { id } => {
            manager.remove(id)?;
            Response::Removed {
                id,
                restored_source: None,
            }
        }
        Request::ReplaceCurrent { .. } => {
            return Err(crate::virtual_display::Error::Unsupported.into());
        }
        Request::RestoreReplaced { id } => {
            let restored = manager.restore_replaced(id, None, |_| {})?;
            Response::Removed {
                id,
                restored_source: restored,
            }
        }
    })
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Packet {
    Request { id: u64, command: Request },
    Response { id: u64, response: Response },
}
fn parse(bytes: &[u8]) -> Option<Packet> {
    if bytes.len() > MAX_JSON {
        return None;
    }
    let packet: Packet = serde_json::from_slice(bytes).ok()?;
    match &packet {
        Packet::Request { id, .. } | Packet::Response { id, .. } if *id == 0 => None,
        Packet::Response {
            response: Response::Snapshot { displays, .. },
            ..
        } if displays.len() > 16 => None,
        _ => Some(packet),
    }
}
async fn send(channel: &RTCDataChannel, packet: Packet) -> Result<()> {
    let bytes = serde_json::to_vec(&packet)?;
    ensure!(
        bytes.len() <= MAX_JSON,
        "virtual display response is too large"
    );
    ensure!(
        channel.ready_state() == RTCDataChannelState::Open,
        "virtual display channel closed"
    );
    let length = bytes.len();
    let written =
        tokio::time::timeout(Duration::from_secs(2), channel.send(&bytes.into())).await??;
    ensure!(written == length, "partial virtual display response");
    Ok(())
}
pub(crate) fn offered(description: &RTCSessionDescription) -> bool {
    let mut values = description
        .sdp
        .lines()
        .filter(|line| line.starts_with("a=x-eclipse-virtual-display:"));
    values.next() == Some(ATTRIBUTE) && values.next().is_none()
}
pub(crate) fn advertise(description: &mut RTCSessionDescription) {
    description.sdp.push_str(ATTRIBUTE);
    description.sdp.push_str("\r\n");
}
// Capability, authorization and channel readiness are independent. The old
// capability remains permission-gated for existing peers; the optional status
// explains why it was omitted without changing the strict v1 JSON envelope.
pub(crate) fn advertise_status(description: &mut RTCSessionDescription, supported: bool, permitted: bool) {
    let value = if !supported { "unsupported" } else if permitted { "allowed" } else { "denied" };
    description.sdp.push_str(&format!("{STATUS_ATTRIBUTE}1 {value}\r\n"));
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    #[default]
    Connecting,
    Ready,
    PermissionRequired,
    Unsupported,
    Unknown,
    Disconnected,
}
impl Availability {
    pub fn message(self) -> Option<&'static str> {
        Some(uu_i18n::text(match self {
            Self::Ready => return None,
            Self::Connecting => "正在连接远端虚拟显示器管理通道，请稍候。",
            Self::PermissionRequired => "远端支持虚拟显示器，但未授予本设备管理权限。请在远端“服务管理 → 配对设置 → 已授权设备”中开启本设备的“管理服务和连接权限”，然后重新连接。",
            Self::Unsupported => "此远端未提供虚拟显示器管理（需要 Windows 或支持 Sway 的 Linux 主机）。",
            Self::Unknown => "远端未报告虚拟显示器管理状态。请检查远端是否为 Windows 或 Linux Sway 主机、后台版本及本设备的管理授权。",
            Self::Disconnected => "虚拟显示器管理通道已断开，请重新连接串流后重试。",
        }))
    }
}
fn negotiated_availability(description: &RTCSessionDescription) -> Availability {
    let mut values = description.sdp.lines().filter_map(|line|line.strip_prefix(STATUS_ATTRIBUTE));
    let value = values.next();
    if values.next().is_none() {
        match value {
            Some("1 denied") => return Availability::PermissionRequired,
            Some("1 unsupported") => return Availability::Unsupported,
            _ => {},
        }
    }
    if offered(description) { Availability::Connecting } else { Availability::Unknown }
}
pub(crate) fn accepts(channel: &RTCDataChannel) -> bool {
    channel.label() == LABEL
        && channel.ordered()
        && channel.max_retransmits() == 0
        && channel.max_packet_lifetime() == 0
}

struct Command {
    id: u64,
    request: Request,
}
#[derive(Default)]
pub struct Client {
    pub available: AtomicBool,
    next: AtomicU64,
    state: Mutex<ClientState>,
}
#[derive(Default)]
struct ClientState {
    epoch: u64,
    availability: Availability,
    sender: Option<mpsc::Sender<Command>>,
    responses: std::collections::VecDeque<(u64, Response)>,
    catalog: Option<(Status,Vec<Display>)>,
    catalog_updated:Option<std::time::Instant>,
    slots:Vec<Slot>,
}
impl Client {
    pub fn availability(&self) -> Availability { self.state.lock().unwrap().availability }
    pub(crate) fn negotiated(&self, description: &RTCSessionDescription) -> bool {
        let mut state = self.state.lock().unwrap();
        // Retire callbacks from the previous media epoch even when this answer
        // has no management channel at all.
        state.epoch += 1;
        self.available.store(false, Ordering::Release);
        state.sender.take();
        state.responses.clear();
        state.catalog = None;
        state.catalog_updated = None;
        state.slots.clear();
        state.availability = negotiated_availability(description);
        state.availability == Availability::Connecting
    }
    pub fn snapshot(&self)->Option<(Status,Vec<Display>)> {self.state.lock().unwrap().catalog.clone()}
    pub fn catalog_updated(&self)->Option<std::time::Instant> {self.state.lock().unwrap().catalog_updated}
    pub fn slots(&self)->Vec<Slot> {self.state.lock().unwrap().slots.clone()}
    pub fn request(&self, request: Request) -> Result<u64> {
        let state = self.state.lock().unwrap();
        ensure!(
            self.available.load(Ordering::Acquire),
            "{}",
            state.availability.message().unwrap_or_else(||uu_i18n::text("虚拟显示器管理通道已断开，请重新连接串流后重试。"))
        );
        let id = self
            .next
            .fetch_add(1, Ordering::Relaxed)
            .checked_add(1)
            .context("virtual display request ID overflow")?;
        state
            .sender
            .as_ref()
            .context("virtual display channel closed")?
            .try_send(Command { id, request })
            .context("virtual display request queue full or closed")?;
        Ok(id)
    }
    pub fn take_response(&self, id: u64) -> Option<Response> {
        let mut state = self.state.lock().unwrap();
        let responses = &mut state.responses;
        let at = responses.iter().position(|r| r.0 == id)?;
        responses.remove(at).map(|r| r.1)
    }
    fn attach(&self) -> (u64, mpsc::Receiver<Command>) {
        let mut state = self.state.lock().unwrap();
        self.available.store(false, Ordering::Release);
        state.availability = Availability::Connecting;
        state.responses.clear();
        state.catalog=None;
        state.catalog_updated=None;
        state.slots.clear();
        state.epoch += 1;
        let (sender, receiver) = mpsc::channel(4);
        state.sender = Some(sender);
        (state.epoch, receiver)
    }
    fn opened(&self, epoch: u64) {
        let mut state = self.state.lock().unwrap();
        if state.epoch == epoch && state.sender.is_some() {
            state.availability = Availability::Ready;
            self.available.store(true, Ordering::Release);
            let id=self.next.fetch_add(1,Ordering::Relaxed)+1;
            if let Some(sender)=&state.sender {let _=sender.try_send(Command{id,request:Request::Inspect});}
        }
    }
    fn disconnect(&self, epoch: u64) {
        let mut state = self.state.lock().unwrap();
        if state.epoch == epoch {
            self.available.store(false, Ordering::Release);
            state.availability = Availability::Disconnected;
            state.sender.take();
            state.catalog=None;
            state.catalog_updated=None;
            state.slots.clear();
        }
    }
    fn receive(&self, epoch: u64, id: u64, response: Response) {
        let mut state = self.state.lock().unwrap();
        if state.epoch != epoch || state.sender.is_none() {
            return;
        }
        match &response {
            Response::Snapshot{status,displays,slots}=>{state.catalog=Some((status.clone(),displays.clone()));state.slots=slots.clone();state.catalog_updated=Some(std::time::Instant::now());},
            Response::Created{display}=>if let Some((_,displays))=&mut state.catalog {displays.retain(|d|d.id!=display.id);displays.push(display.clone());},
            Response::Removed{id,..}=>if let Some((_,displays))=&mut state.catalog {displays.retain(|d|d.id!=*id);},
            _=>{},
        }
        let responses = &mut state.responses;
        if responses.len() == 16 {
            responses.pop_front();
        }
        responses.push_back((id, response));
    }
}

pub(crate) struct Host {
    manager: Arc<Manager>,
    owner: uuid::Uuid,
    context: SessionContext,
    stopped: AtomicBool,
    busy: AtomicBool,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    initial: InitialLease,
}
#[derive(Default)]
struct InitialLease(Mutex<Option<(Spec,SessionDisplayLifetime,std::result::Result<Display,InitialFailure>)>>);
#[derive(Clone)]
enum InitialFailure {
    Refresh(crate::virtual_display::RefreshAlternative),
    Other(String),
}
impl InitialFailure {
    fn into_error(self) -> anyhow::Error {
        match self { Self::Refresh(alternative) => alternative.into(), Self::Other(message) => anyhow::Error::msg(message) }
    }
}
impl InitialLease {
    fn prepare(&self,spec:Spec,create:impl FnOnce()->Result<Display>)->Result<Display> {
        self.prepare_with_lifetime(spec,SessionDisplayLifetime::Temporary,create)
    }
    fn prepare_with_lifetime(&self,spec:Spec,lifetime:SessionDisplayLifetime,create:impl FnOnce()->Result<Display>)->Result<Display> {
        spec.validate()?;
        let mut state=self.0.lock().unwrap();
        if let Some((previous,previous_lifetime,result))=&*state {
            ensure!(*previous==spec && *previous_lifetime==lifetime,"initial virtual display specification cannot change");
            return result.clone().map_err(InitialFailure::into_error);
        }
        // A failed mutation may have a partially applied OS transaction. Cache
        // its terminal outcome as well, never silently repeat an accepted Create.
        let result = create().map_err(|error| {
            if lifetime == SessionDisplayLifetime::Transient {
                if let Some(crate::virtual_display::Error::AlternativeRefresh(alternative)) = error.downcast_ref() {
                    return InitialFailure::Refresh(*alternative);
                }
            }
            InitialFailure::Other(error_message(&error))
        });
        *state=Some((spec,lifetime,result.clone()));
        result.map_err(InitialFailure::into_error)
    }
}
impl Host {
    /// Called on a blocking worker after authentication and before capture.
    /// The outer connection lifetime owns cleanup, including failed startup.
    pub fn prepare_initial(&self,spec:Spec)->Result<Display> {
        self.prepare_initial_with_lifetime(spec,SessionDisplayLifetime::Temporary)
    }
    pub fn prepare_initial_with_lifetime(&self,spec:Spec,lifetime:SessionDisplayLifetime)->Result<Display> {
        self.authorize()?;
        self.initial.prepare_with_lifetime(spec,lifetime,|| {
            self.authorize()?;
            let display=self.manager.create_for_session_lifetime(self.owner,spec,lifetime,self.context.session_id.as_deref())?;
            if let Err(error)=self.authorize() {
                self.manager.remove_session(self.owner,display.id)?;
                return Err(error);
            }
            Ok(display)
        })
    }
    pub(crate) fn select_source(
        &self,
        allow_headless: bool,
        select: impl FnOnce(Option<&str>) -> Result<uu_capture::CaptureSource>,
    ) -> Result<uu_capture::CaptureSource> {
        ensure!(!self.stopped.load(Ordering::Acquire), "virtual display connection ended");
        self.manager.select_session_source(self.owner, allow_headless && self.context.permissions.view, select)
    }
    pub fn permitted(context: &SessionContext) -> bool {
        if context.session_id.as_deref().is_some_and(|id| context.access.sessions.guest(id)) {
            return false;
        }
        context
            .access
            .peer_permissions(&context.peer)
            .ok()
            .flatten()
            .is_some_and(|(_, permissions)| permissions.details().manage_server)
    }
    fn authorize(&self) -> Result<()> {
        ensure!(
            !self.stopped.load(Ordering::Acquire),
            "virtual display connection ended"
        );
        ensure!(
            Self::permitted(&self.context),
            "{}",
            Availability::PermissionRequired.message().unwrap()
        );
        Ok(())
    }
    fn execute(
        &self,
        request: Request,
        displays: &crate::native_displays::Host,
    ) -> Result<(Response, bool)> {
        self.authorize()?;
        let mut renew_display = false;
        let response = match request {
            Request::Inspect => snapshot(&self.manager, SlotVisibility::Active)?,
            Request::Add=>Response::Created{display:self.manager.add_display()?},
            Request::SetRestoreLayout{id,restore}=>{
                self.manager.set_restore_layout(id,restore)?;
                snapshot(&self.manager, SlotVisibility::Hidden)?
            },
            Request::SetEnabled{id,enabled}=>{
                let owned=self.manager.list()?.into_iter().find(|d|d.id==id).context("unknown display definition")?;
                ensure!(owned.owner==Owner::Manual||owned.owner==Owner::Session(self.owner),"display belongs to another connection");
                ensure!(enabled||!displays.references_source(&owned.source),"{}",uu_i18n::text("请先切换到另一显示器，再禁用当前虚拟屏"));
                self.manager.set_enabled(id,enabled)?;
                displays.refresh()?;
                snapshot(&self.manager, SlotVisibility::Hidden)?
            },
            Request::SetLimit{limit}=>{
                self.manager.set_limit_persisted(limit)?;
                snapshot(&self.manager, SlotVisibility::Active)?
            }
            Request::Create { spec } | Request::CreatePersistent { spec } => {
                let persistent=matches!(request,Request::CreatePersistent{..});
                let display = self.manager.create_for_session(self.owner,spec,persistent,self.context.session_id.as_deref())?;
                // Revocation or cancellation while Windows was applying the
                // target cannot leave a new display owned by an expired grant.
                if let Err(error) = self.authorize() {
                    self.manager.remove_session(self.owner, display.id)?;
                    return Err(error);
                }
                if let Err(error) = displays.refresh_source(&display.source) {
                    self.manager.remove_session(self.owner, display.id)?;
                    return Err(error);
                }
                Response::Created { display }
            }
            Request::ReplaceCurrent { spec, target_source } => {
                let source = displays
                    .resolve_source(target_source.as_deref())
                    .context(uu_i18n::text("无法识别要替换的当前显示器"))?;
                let display = self.manager.replace_for_session(
                    self.owner,
                    spec,
                    &source,
                    |new_source| displays.stage_source(new_source),
                )?;
                if let Err(error) = self.authorize() {
                    let _ = self.manager.restore_replaced(
                        display.id,
                        Some(Owner::Session(self.owner)),
                        |restored| {
                            if let Some(restored) = restored {
                                displays.stage_source(restored);
                            }
                        },
                    );
                    return Err(error);
                }
                renew_display = true;
                Response::Created { display }
            }
            Request::RestoreReplaced { id } => {
                let owned = self.manager.list()?.into_iter().find(|display| {
                    display.id == id && display.replaced_display.is_some()
                });
                let owned = owned.context(uu_i18n::text("未找到可恢复的替换虚拟屏"))?;
                let was_viewing = displays.references_source(&owned.source);
                let restored = self.manager.restore_replaced(id, None, |source| {
                    if was_viewing {
                        if let Some(source) = source {
                            displays.stage_source(source);
                        }
                    }
                })?;
                if was_viewing && restored.is_some() {
                    renew_display = true;
                } else {
                    let _ = displays.refresh();
                }
                Response::Removed {
                    id,
                    restored_source: restored,
                }
            }
            Request::SetPersistent{id,persistent}=>{
                let owned=self.manager.list()?.into_iter().any(|d|d.id==id&&(d.owner==Owner::Session(self.owner)||d.owner==Owner::Manual));
                ensure!(owned,"{}",uu_i18n::text("此虚拟屏属于其它连接或由源机手动创建"));
                self.manager.set_persistent(id,persistent)?;
                snapshot(&self.manager, SlotVisibility::Active)?
            },
            Request::Configure{id,name,spec}=>{
                let owned=self.manager.list()?.into_iter().any(|d|d.id==id&&(d.owner==Owner::Session(self.owner)||d.owner==Owner::Manual));
                ensure!(owned,"{}",uu_i18n::text("此虚拟屏属于其它连接或由源机手动创建"));
                self.manager.configure_display(id,name,spec)?;
                displays.refresh()?;
                snapshot(&self.manager, SlotVisibility::Active)?
            },
            Request::Remove { id } => {
                let owned = self.manager.list()?.into_iter().find(|display| {
                    display.id == id && (display.owner == Owner::Session(self.owner)||display.owner==Owner::Manual)
                });
                let owned = owned.context(uu_i18n::text("此虚拟屏属于其它连接或由源机手动创建"))?;
                if owned.replaced_display.is_some() {
                    let was_viewing = displays.references_source(&owned.source);
                    let restored = self.manager.restore_replaced(id, None, |source| {
                        if was_viewing {
                            if let Some(source) = source {
                                displays.stage_source(source);
                            }
                        }
                    })?;
                    if was_viewing && restored.is_some() {
                        renew_display = true;
                    } else {
                        let _ = displays.refresh();
                    }
                    Response::Removed {
                        id,
                        restored_source: restored,
                    }
                } else {
                    ensure!(
                        !displays.references_source(&owned.source),
                        "{}",
                        uu_i18n::text("请先切换到另一显示器，再移除当前或正在切换的虚拟屏")
                    );
                    self.manager.remove(id)?;
                    displays.refresh()?;
                    Response::Removed {
                        id,
                        restored_source: None,
                    }
                }
            }
        };
        Ok((response, renew_display))
    }
}

/// Held by the outer authenticated host future, independently of channel
/// callbacks. Dropping one media epoch must not remove connection-owned screens.
pub(crate) struct Lifetime {
    host: Option<Arc<Host>>,
    guard: Option<crate::virtual_display::SessionGuard>,
}
impl Lifetime {
    pub fn new(context: Option<SessionContext>, desktop: bool) -> Self {
        let platform_supported = cfg!(windows)
            || (cfg!(target_os = "linux") && !uu_capture::uses_desktop_portal());
        if !platform_supported || !desktop {
            return Self {
                host: None,
                guard: None,
            };
        }
        let Some(context) = context else {
            return Self {
                host: None,
                guard: None,
            };
        };
        let manager = Manager::shared();
        let owner = uuid::Uuid::new_v4();
        let guard = manager.session_guard(owner);
        Self {
            host: Some(Arc::new(Host {
                manager,
                owner,
                context,
                stopped: AtomicBool::new(false),
                busy: AtomicBool::new(false),
                worker: Mutex::new(None),
                initial: InitialLease::default(),
            })),
            guard: Some(guard),
        }
    }
    pub fn host(&self) -> Option<Arc<Host>> {
        self.host.clone()
    }
    pub async fn shutdown(&self) {
        if let Some(host) = &self.host {
            let worker = {
                let mut worker = host.worker.lock().unwrap();
                host.stopped.store(true, Ordering::Release);
                worker.take()
            };
            if let Some(worker) = worker {
                if let Err(error) = worker.await {
                    tracing::warn!(%error,"virtual display request worker failed");
                }
            }
            let manager = host.manager.clone();
            let owner = host.owner;
            match tokio::task::spawn_blocking(move || manager.release_session(owner)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error,"virtual display cleanup remains pending"),
                Err(error) => tracing::warn!(%error,"virtual display cleanup worker failed"),
            }
        }
    }
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        if let Some(host) = &self.host {
            host.stopped.store(true, Ordering::Release);
        }
        self.guard.take();
    }
}
pub(crate) fn host_channel(
    channel: Arc<RTCDataChannel>,
    host: Arc<Host>,
    displays: Arc<crate::native_displays::Host>,
    controls: Arc<crate::native_control::HostControl>,
) {
    let weak = Arc::downgrade(&channel);
    channel.on_message(Box::new(move |message| {
        let host = host.clone();
        let weak = weak.clone();
        let displays = displays.clone();
        let controls = controls.clone();
        let packet = parse(&message.data);
        Box::pin(async move {
            let Some(Packet::Request { id, command }) = packet else {
                return;
            };
            let Some(channel) = weak.upgrade() else {
                return;
            };
            if host.busy.load(Ordering::Acquire) {
                let _ = send(
                    &channel,
                    Packet::Response {
                        id,
                        response: Response::Error {
                            message: uu_i18n::text("另一项虚拟显示器操作尚未完成").into(),
                        },
                    },
                )
                .await;
                return;
            }
            let mut slot = host.worker.lock().unwrap();
            if host.stopped.load(Ordering::Acquire) || host.busy.swap(true, Ordering::AcqRel) {
                return;
            }
            let owner = host.clone();
            // Never hold the SCTP read callback while Windows changes topology.
            // At most one owned task is outstanding per connection; normal
            // shutdown waits for it before closing its display leases.
            *slot = Some(tokio::spawn(async move {
                let hold_renewal = matches!(
                    command,
                    Request::ReplaceCurrent { .. }
                        | Request::RestoreReplaced { .. }
                        | Request::Remove { .. }
                );
                // Keep DXGI-triggered DisplayModeChanged renewals waiting until
                // the topology swap finishes staging the new source AND this
                // management reply is delivered on the current data channel.
                let renewal_guard = if hold_renewal {
                    Some(controls.hold_mode_renewal().await)
                } else {
                    None
                };
                let worker = owner.clone();
                let worker_displays = displays.clone();
                let result = tokio::task::spawn_blocking(move || {
                    worker.execute(command, &worker_displays)
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r);
                if !owner.stopped.load(Ordering::Acquire) {
                    let (response, renew_display) = match result {
                        Ok((response, renew)) => (response, renew),
                        Err(error) => (
                            Response::Error {
                                message: error_message(&error)
                                    .chars()
                                    .filter(|c| !c.is_control())
                                    .take(512)
                                    .collect(),
                            },
                            false,
                        ),
                    };
                    let _ = send(&channel, Packet::Response { id, response }).await;
                    drop(renewal_guard);
                    if renew_display && !owner.stopped.load(Ordering::Acquire) {
                        if let Err(error) = controls.request_mode_renewal(&displays).await {
                            tracing::debug!(%error, "display mode renewal skipped after replacement");
                        }
                    }
                } else {
                    drop(renewal_guard);
                }
                owner.busy.store(false, Ordering::Release);
            }));
        })
    }));
}
pub(crate) async fn viewer_channel(
    pc: &RTCPeerConnection,
    stats: Arc<crate::media::MediaStats>,
) -> Result<Viewer> {
    let channel = pc
        .create_data_channel(
            LABEL,
            Some(RTCDataChannelInit {
                ordered: Some(true),
                ..Default::default()
            }),
        )
        .await?;
    let (epoch, mut commands) = stats.virtual_displays.attach();
    let weak = Arc::downgrade(&channel);
    let incoming = Arc::downgrade(&stats);
    channel.on_message(Box::new(move |message| {
        if let Some(Packet::Response { id, response }) = parse(&message.data) {
            if let Some(stats) = incoming.upgrade() {
                stats.virtual_displays.receive(epoch, id, response);
            }
        }
        Box::pin(async {})
    }));
    let opened = Arc::downgrade(&stats);
    channel.on_open(Box::new(move || {
        if let Some(stats) = opened.upgrade() {
            stats.virtual_displays.opened(epoch);
        }
        Box::pin(async {})
    }));
    let closed = Arc::downgrade(&stats);
    channel.on_close(Box::new(move || {
        if let Some(stats) = closed.upgrade() {
            stats.virtual_displays.disconnect(epoch);
        }
        Box::pin(async {})
    }));
    let client = Arc::downgrade(&stats);
    let task = tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            let Some(channel) = weak.upgrade() else {
                break;
            };
            if let Err(error) = send(
                &channel,
                Packet::Request {
                    id: command.id,
                    command: command.request,
                },
            )
            .await
            {
                stats.virtual_displays.receive(
                    epoch,
                    command.id,
                    Response::Error {
                        message: error.to_string(),
                    },
                );
                break;
            }
        }
        stats.virtual_displays.disconnect(epoch);
    });
    Ok(Viewer {
        _channel: channel,
        task: Some(task),
        client,
        epoch,
    })
}
pub(crate) struct Viewer {
    _channel: Arc<RTCDataChannel>,
    task: Option<tokio::task::JoinHandle<()>>,
    client: std::sync::Weak<crate::media::MediaStats>,
    epoch: u64,
}
impl Viewer {
    pub async fn close(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(stats) = self.client.upgrade() {
            stats.virtual_displays.disconnect(self.epoch);
        }
    }
}
impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        if let Some(stats) = self.client.upgrade() {
            stats.virtual_displays.disconnect(self.epoch);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn failed_initial_creation_retains_the_provider_reason_for_the_controller() {
        let status=crate::virtual_display::preparation::Status {
            phase:crate::virtual_display::preparation::Phase::Failed,
            configured_capacity:None,targets:0,available:0,requested_capacity:2,queued:false,
            error:Some("generated exact Windows readback failure".into()),
        };
        let message=super::error_message(&crate::virtual_display::Error::Preparation(status.clone()).into());
        assert!(message.starts_with(&super::preparation_message(&status)));
        assert!(message.contains("generated exact Windows readback failure"));
    }
    use super::*;
    #[test]
    fn a_failed_transient_lease_retains_checked_rate_advice_and_does_not_apply_it() {
        use crate::virtual_display::{Error, RefreshAlternative};
        let spec = Spec { refresh_millihz: 60_026, ..Spec::default() };
        let alternative = RefreshAlternative::nearest_integer(spec).unwrap();
        for lifetime in [SessionDisplayLifetime::Transient, SessionDisplayLifetime::Temporary] {
            let lease = InitialLease::default();
            let failure = lease.prepare_with_lifetime(spec, lifetime, || Err(Error::AlternativeRefresh(alternative).into())).unwrap_err();
            let expected = (lifetime == SessionDisplayLifetime::Transient).then_some(&alternative);
            assert_eq!(failure.downcast_ref::<RefreshAlternative>(), expected);
            let repeated = lease.prepare_with_lifetime(spec, lifetime, || panic!("failed allocation must not run again")).unwrap_err();
            assert_eq!(repeated.downcast_ref::<RefreshAlternative>(), expected);
        }
    }

    #[test]
    fn initial_lease_is_connection_scoped_idempotent_and_never_repeats_an_accepted_mutation() {
        use std::sync::atomic::AtomicUsize;
        let calls=AtomicUsize::new(0);let spec=Spec::default();let owner=uuid::Uuid::new_v4();
        let display=Display{id:LeaseId(uuid::Uuid::new_v4()),owner:Owner::Session(owner),spec,actual:Some(spec),name:"generated".into(),source:"display-b".into(),active:true,detached:false,persistent:false,enabled:true,restore_layout:true,cleanup_pending:false,last_error:None,replaced_display:None};
        let lease=InitialLease::default();
        assert_eq!(lease.prepare(spec,||{calls.fetch_add(1,Ordering::SeqCst);Ok(display.clone())}).unwrap(),display);
        assert_eq!(lease.prepare(spec,||panic!("same connection must reuse its lease")).unwrap(),display);
        assert!(lease.prepare(Spec{width:1280,..spec},||panic!("different intent must fail before creation")).is_err());
        assert_eq!(calls.load(Ordering::SeqCst),1);
        let another=InitialLease::default();
        another.prepare(spec,||{calls.fetch_add(1,Ordering::SeqCst);Ok(Display{id:LeaseId(uuid::Uuid::new_v4()),owner:Owner::Session(uuid::Uuid::new_v4()),..display})}).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst),2);
        let failed=InitialLease::default();assert!(failed.prepare(spec,||anyhow::bail!("generated partial transaction failure")).is_err());
        assert!(failed.prepare(spec,||panic!("failed accepted request must not be repeated")).is_err());
        assert!(failed.prepare(Spec{width:0,..spec},||panic!("invalid spec")).is_err());
    }
    #[test]
    fn invalid_or_oversized_wire_and_duplicate_capabilities_are_rejected() {
        assert!(parse(
            br#"{"type":"request","id":1,"command":{"action":"prepare_slot","id":"untrusted"}}"#
        )
        .is_none());
        assert!(matches!(
            parse(
                br#"{"type":"request","id":2,"command":{"action":"replace_current","spec":{"width":2880,"height":1800,"refresh_millihz":120000,"hdr":false},"target_source":"\\\\.\\DISPLAY2"}}"#
            ),
            Some(Packet::Request {
                id: 2,
                command: Request::ReplaceCurrent { spec, target_source: Some(src) }
            }) if spec.width == 2880 && spec.height == 1800 && src == r"\\.\DISPLAY2"
        ));
        let restore_id = LeaseId(uuid::Uuid::new_v4());
        let restore_wire = serde_json::to_vec(&Packet::Request {
            id: 3,
            command: Request::RestoreReplaced { id: restore_id },
        })
        .unwrap();
        assert!(matches!(
            parse(&restore_wire),
            Some(Packet::Request {
                id: 3,
                command: Request::RestoreReplaced { id }
            }) if id == restore_id
        ));
        let removed_plain = serde_json::to_vec(&Packet::Response {
            id: 4,
            response: Response::Removed {
                id: restore_id,
                restored_source: None,
            },
        })
        .unwrap();
        assert!(
            !String::from_utf8_lossy(&removed_plain).contains("restored_source"),
            "plain Removed keeps backward-compatible wire JSON"
        );
        let removed_restored = serde_json::to_vec(&Packet::Response {
            id: 5,
            response: Response::Removed {
                id: restore_id,
                restored_source: Some(r"\\.\DISPLAY2".into()),
            },
        })
        .unwrap();
        assert!(matches!(
            parse(&removed_restored),
            Some(Packet::Response {
                id: 5,
                response: Response::Removed {
                    id,
                    restored_source: Some(src)
                }
            }) if id == restore_id && src == r"\\.\DISPLAY2"
        ));
        assert!(parse(br#"{"type":"request","id":1,"command":{"action":"create","spec":{"width":1920,"height":1080,"refresh_millihz":60000,"hdr":false}},"unknown":true}"#).is_none());
        assert!(parse(br#"{"type":"request","id":0,"command":{"action":"inspect"}}"#).is_none());
        assert!(parse(&vec![b' '; MAX_JSON + 1]).is_none());
        let mut description = RTCSessionDescription::default();
        assert!(!offered(&description));
        advertise(&mut description);
        assert!(offered(&description));
        advertise(&mut description);
        assert!(!offered(&description));
    }
    #[test]
    fn unavailable_client_cannot_queue_work_and_responses_keep_their_request_identity() {
        let client = Client::default();
        assert!(client.request(Request::Inspect).is_err());
        let (epoch, mut requests) = client.attach();
        client.opened(epoch);
        assert!(matches!(requests.try_recv().unwrap().request,Request::Inspect),"opening reads the host catalog once");
        let id = client.request(Request::Inspect).unwrap();
        assert_eq!(requests.try_recv().unwrap().id, id);
        client.receive(
            epoch,
            id,
            Response::Error {
                message: "generated failure".into(),
            },
        );
        assert!(client.take_response(id + 1).is_none());
        assert!(matches!(
            client.take_response(id),
            Some(Response::Error { .. })
        ));
        client.disconnect(epoch);
        assert!(client.request(Request::Inspect).is_err());
        let (new_epoch, _) = client.attach();
        client.opened(new_epoch);
        client.disconnect(epoch);
        client.receive(
            epoch,
            12,
            Response::Error {
                message: "stale".into(),
            },
        );
        assert!(client.available.load(Ordering::Acquire));
        assert!(client.take_response(12).is_none());
    }
    #[test]
    fn management_status_distinguishes_support_permission_and_legacy_answers() {
        let mut description=RTCSessionDescription::default();
        assert_eq!(negotiated_availability(&description),Availability::Unknown);
        advertise_status(&mut description,true,false);
        assert_eq!(negotiated_availability(&description),Availability::PermissionRequired);
        let mut supported=RTCSessionDescription::default();
        advertise(&mut supported);advertise_status(&mut supported,true,true);
        assert_eq!(negotiated_availability(&supported),Availability::Connecting);
        let mut unsupported=RTCSessionDescription::default();
        advertise_status(&mut unsupported,false,false);
        assert_eq!(negotiated_availability(&unsupported),Availability::Unsupported);
        let mut legacy=RTCSessionDescription::default();advertise(&mut legacy);
        assert_eq!(negotiated_availability(&legacy),Availability::Connecting);
        let mut future=RTCSessionDescription::default();future.sdp.push_str(&format!("{STATUS_ATTRIBUTE}2 denied\r\n"));
        assert_eq!(negotiated_availability(&future),Availability::Unknown);
        advertise_status(&mut description,true,false);
        assert_eq!(negotiated_availability(&description),Availability::Unknown,"ambiguous status must not masquerade as a known authorization result");
    }
    #[test]
    fn media_renegotiation_retires_old_callbacks_even_without_a_new_channel() {
        let client=Client::default();
        let (old,mut commands)=client.attach();client.opened(old);commands.try_recv().unwrap();
        assert_eq!(client.availability(),Availability::Ready);
        let mut denied=RTCSessionDescription::default();advertise_status(&mut denied,true,false);
        assert!(!client.negotiated(&denied));
        client.disconnect(old);client.opened(old);
        assert_eq!(client.availability(),Availability::PermissionRequired);
        let error=client.request(Request::Inspect).unwrap_err().to_string();
        assert_eq!(error,Availability::PermissionRequired.message().unwrap());
        assert!(!error.contains("更新后台"));
        let mut allowed=RTCSessionDescription::default();advertise(&mut allowed);advertise_status(&mut allowed,true,true);
        assert!(client.negotiated(&allowed));
        assert_eq!(client.availability(),Availability::Connecting);
        assert!(client.request(Request::Add).is_err());
        let (current,mut commands)=client.attach();client.opened(current);commands.try_recv().unwrap();
        assert_eq!(client.availability(),Availability::Ready);
        assert!(client.request(Request::Inspect).is_ok());
        client.disconnect(current);client.opened(current);
        assert_eq!(client.availability(),Availability::Disconnected,"late on_open must not resurrect a closed channel");
    }
}

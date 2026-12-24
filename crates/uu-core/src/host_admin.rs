//! Authenticated host management over the existing native control channel.
//! Generic remote administration stays read-only. The live session center
//! has a separate, narrowly typed contract checked against the active lease.
pub mod center;
use crate::{device_book::{Sharing,Store},device_trust::{InputPermissions,Permissions},shared_host::SessionContext};
use anyhow::{ensure,Context,Result};
use serde::{Deserialize,Serialize};
use sha2::{Digest,Sha256};
use std::sync::{atomic::{AtomicBool,AtomicU64,Ordering},Arc,Mutex};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum InputDevice { Keyboard, Mouse, Gamepad }

impl InputDevice {
    pub fn enabled(self, value: InputPermissions) -> bool {
        match self {
            Self::Keyboard => value.keyboard,
            Self::Mouse => value.mouse,
            Self::Gamepad => value.gamepad,
        }
    }
    pub fn set(self, value: &mut InputPermissions, enabled: bool) {
        match self {
            Self::Keyboard => value.keyboard = enabled,
            Self::Mouse => value.mouse = enabled,
            Self::Gamepad => value.gamepad = enabled,
        }
    }
}

#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(tag="action",rename_all="snake_case",deny_unknown_fields)]
pub enum Request {
    Inspect,
    Save {revision:String,settings:Sharing,restart:bool},
    Permissions {peer:String,permissions:Permissions},
    SessionControls,
    SessionCenter,
    SessionCenterWithPointers,
    Collaboration {session:String, enabled:bool},
    StreamCenter {command: center::Command},
    PickedFiles {id: uuid::Uuid, paths: Vec<std::path::PathBuf>},
    SetHostInput {policy:crate::host_input::Policy},
    SetLockPolicy {policy:crate::host_lock::Policy},
    LockDesktop,
    PauseHostInput {paused:bool},
    AllViewOnly,
    ClientInput {session:String, device:InputDevice, enabled:bool},
    DisconnectClient {session:String},
    SessionPermissions {session:String,input:InputPermissions},
    SessionQuality {session:String,update:crate::native_quality::Update},
    SessionDisplay {session:String,id:i32},
    SessionPushFiles {session:String,paths:Vec<std::path::PathBuf>},
    ChatPoll {after_id:u64},
    ChatSend {session:Option<String>,text:String},
    ChatClear,
    Disconnect {session:String},
}
impl Request {
    pub fn is_mutation(&self)->bool { !matches!(self,Self::Inspect|Self::SessionControls|Self::SessionCenter|Self::SessionCenterWithPointers|Self::ChatPoll{..}) }
}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub id:String,
    pub peer:String,
    pub name:String,
    pub status:String,
    pub permissions:Permissions,
}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionControl {
    pub id:String,
    pub peer:String,
    pub name:String,
    pub status:String,
    pub permissions:Permissions,
    pub control:Option<crate::shared_host::SessionControlSnapshot>,
}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCenter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picker: Option<center::Picker>,
    #[serde(default)]
    pub desktop:Option<crate::host_lock::Status>,
    pub input:crate::host_input::Snapshot,
    pub sessions:Vec<SessionControl>,
}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    pub active:Sharing,
    pub saved:Sharing,
    pub revision:String,
    pub monitors:Vec<(String,String)>,
    pub portal:bool,
}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub own_permissions:Permissions,
    pub connections:Vec<Connection>,
    pub server:Option<ServerSettings>,
}
#[derive(Clone,Debug,Serialize,Deserialize)]
#[serde(tag="result",rename_all="snake_case",deny_unknown_fields)]
pub enum Response {
    Snapshot {snapshot:Snapshot},
    SessionControls {sessions:Vec<SessionControl>},
    SessionCenter {center:SessionCenter},
    StreamCenter {view: center::View},
    FilesQueued {selected:usize},
    ChatMessages {
        messages: Vec<crate::chat::ChatMessage>,
        latest_id: u64,
        latest_client_id: u64,
        targets: Vec<crate::chat::ChatTarget>,
    },
    ChatSent {message: crate::chat::ChatMessage},
    Saved {restart:bool},
    Applied,
    Error {message:String},
}
pub(crate) struct Command {pub id:u64,pub request:Request}
#[derive(Default)]
pub struct Client {
    pub center: center::Channel,
    pub available:AtomicBool,
    sender:Mutex<Option<mpsc::Sender<Command>>>,
    next:AtomicU64,
    pub snapshot:Mutex<Option<Snapshot>>,
    pub response:Mutex<Option<(u64,Response)>>,
}
impl Client {
    pub fn request(&self,request:Request)->Result<u64> {
        ensure!(self.available.load(Ordering::Acquire),"{}", uu_i18n::format!("主机未提供连接管理，请更新两端并重新连接"));
        let id=self.next.fetch_add(1,Ordering::Relaxed)+1;
        self.sender.lock().unwrap().as_ref().context(uu_i18n::text("控制通路未连接"))?
            .try_send(Command{id,request}).map_err(|_|anyhow::anyhow!("{}", uu_i18n::format!("管理请求队列已满或连接已关闭")))?;
        Ok(id)
    }
    pub(crate) fn attach(&self)->mpsc::Receiver<Command> {
        self.center.retire();
        self.available.store(false,Ordering::Release);
        *self.snapshot.lock().unwrap()=None;
        *self.response.lock().unwrap()=None;
        let (sender,receiver)=mpsc::channel(8);
        *self.sender.lock().unwrap()=Some(sender);
        receiver
    }
    pub(crate) fn receive(&self,id:u64,response:Response) {
        if self.center.receive(id, &response) || matches!(response, Response::StreamCenter {..}) { return; }
        if let Response::Snapshot{snapshot}=&response {*self.snapshot.lock().unwrap()=Some(snapshot.clone());}
        *self.response.lock().unwrap()=Some((id,response));
    }
    pub(crate) fn disconnect(&self) {
        self.center.retire();
        self.available.store(false,Ordering::Release);
        self.sender.lock().unwrap().take();
    }
}

pub struct Service {
    dialogs:Mutex<center::Dialogs>,
    store:Store,
    active:Mutex<Sharing>,
    restart:Arc<dyn Fn()->Result<()>+Send+Sync>,
}
fn revision(settings:&Sharing)->Result<String> {Ok(hex::encode(Sha256::digest(serde_json::to_vec(settings)?)))}
impl Service {
    pub fn new(store:Store,active:Sharing,restart:impl Fn()->Result<()>+Send+Sync+'static)->Self {
        Self {store,active:Mutex::new(active),restart:Arc::new(restart),dialogs:Mutex::default()}
    }
    /// Snapshot at admission; existing media retains its previous settings.
    pub(crate) fn defaults(&self)->Sharing {self.active.lock().unwrap().clone()}
    fn session_rows(access: &crate::shared_host::Access, only_peer: Option<&str>) -> Vec<SessionControl> {
        access.sessions.details().into_iter()
            .filter(|(_,peer,_)| only_peer.is_none_or(|p| p == peer))
            .map(|(id, peer, status)| {
                let record = access.peer_permissions(&peer).ok().flatten();
                let name = record.as_ref().map_or_else(|| uu_i18n::text("已授权设备").into(), |(device,_)| device.name.clone());
                let permissions = record.map(|(_,p)|p).unwrap_or(Permissions::VIEW);
                let status = match status {
                    crate::native::HostStatus::Streaming { width, height, fps, encoder, audio } =>
                        format!("{width}×{height} · {fps} FPS · {encoder} · {audio}"),
                    _ => uu_i18n::text("正在建立串流").into(),
                };
                let control = access.sessions.session_control_snapshot(&id);
                SessionControl {id, peer, name, status, permissions, control}
            }).collect()
    }
    fn grant(context:&SessionContext)->Result<Permissions> {
        Ok(context.access.peer_permissions(&context.peer)?.context(uu_i18n::text("设备授权已撤销"))?.1)
    }
    pub(crate) fn execute(&self,context:&SessionContext,request:Request)->Result<Response> {
        let grant=Self::grant(context)?;
        self.execute_granted(&context.access, grant, request, false)
    }
    /// Only call after the local OS service-management authority has been checked.
    /// Network requests must use execute() and their current device grant.
    pub fn execute_local_manager(&self, access:&crate::shared_host::Access, request:Request)->Result<Response> {
        let mut details=Permissions::CONTROL.details(); details.manage_server=true;
        self.execute_granted(access,Permissions::CONTROL.with_details(details),request, true)
    }
    pub fn restart_local_manager(&self)->Result<()> {(self.restart)()}
    pub fn begin_community_pairing(&self, config: &crate::Config, access: &crate::shared_host::Access) -> Result<String> {
        let active = self.defaults();
        crate::internet::community::community_mesh_contact(config, access, &active)
    }
    fn execute_granted(&self,access:&crate::shared_host::Access,grant:Permissions,request:Request,local:bool)->Result<Response> {
        grant.validate()?;
        if !local && !matches!(request,Request::Inspect) {
            anyhow::bail!("{}",uu_i18n::text("客户端只能查看此页的主机信息，请在会话中心管理连接"));
        }
        ensure!(!request.is_mutation()||!access.sessions.configuration_switching(),"服务正在切换配置，请稍后重试。");
        if request.is_mutation() {ensure!(grant.details().manage_server,"{}", uu_i18n::format!("本机未授予管理服务和连接权限"));}
        match request {
            Request::Inspect=>{
                let connections=access.sessions.details().into_iter().map(|(id,peer,status)| {
                    let record=access.peer_permissions(&peer).ok().flatten();
                    let name=record.as_ref().map_or_else(||uu_i18n::text("已授权设备").into(),|(device,_)|device.name.clone());
                    let permissions=record.map(|(_,p)|p).unwrap_or(Permissions::VIEW);
                    let status=match status {
                        crate::native::HostStatus::Streaming{width,height,fps,..}=>format!("{width}×{height} · {fps} FPS"),
                        _=>uu_i18n::text("正在建立串流").into(),
                    };
                    Connection{id,peer,name,status,permissions}
                }).collect();
                let server=if grant.details().manage_server {
                    let saved=self.store.read()?.sharing;
                    let monitors=crate::native::monitors().unwrap_or_default().into_iter().map(|m|(m.name.clone(),format!("{} · {}×{}",m.name,m.width,m.height))).collect();
                    Some(ServerSettings{active:self.defaults(),revision:revision(&saved)?,saved,monitors,portal:crate::native::uses_desktop_portal()})
                }else{None};
                Ok(Response::Snapshot{snapshot:Snapshot{own_permissions:grant,connections,server}})
            },
            Request::Save{revision:expected,mut settings,restart}=>{
                settings.validate()?;
                let mut active=self.active.lock().unwrap();
                // The live control center owns these settings; an unrelated
                // media-settings draft must not revert its newer policy.
                settings.host_input=active.host_input;
                settings.lock_after_stream=active.lock_after_stream;
                ensure!(expected.len()==64,"{}", uu_i18n::format!("服务配置版本无效，请重新读取"));
                self.store.edit(|book| {
                    ensure!(revision(&book.sharing)?==expected,"{}", uu_i18n::format!("服务配置已被其它窗口修改，请重新读取后保存"));
                    ensure!(settings.ip_enabled||settings.tailscale_enabled||!settings.plugin_services.is_empty()||settings.mesh_enabled()||book.services.iter().any(|s|s.host_enabled),"{}", uu_i18n::format!("至少保留一个连接入口"));
                    book.sharing=settings.clone();
                    Ok(())
                })?;
                // Listener identity and ports await explicit restart. Media
                // defaults apply to new connections without ending live media.
                let mut next=settings;
                next.name=active.name.clone();
                next.ip_enabled=active.ip_enabled;
                next.tailscale_enabled=active.tailscale_enabled;
                next.ipv6_enabled=active.ipv6_enabled;
                next.service_port=active.service_port;
                next.discovery_port=active.discovery_port;
                next.stream_udp_ports=active.stream_udp_ports;
                next.plugin_services=active.plugin_services.clone();
                next.community_mesh=active.community_mesh.clone();
                next.community_mesh_enabled=active.community_mesh_enabled;
                crate::virtual_display::Manager::shared().set_limit(next.virtual_display_limit)?;
                *active=next;
                Ok(Response::Saved{restart})
            },
            Request::Permissions{peer,permissions}=>{
                permissions.validate()?;
                access.set_permissions(&peer,permissions)?;
                Ok(Response::Applied)
            },
            Request::SessionControls|Request::SessionCenter|Request::SessionCenterWithPointers=>{
                let center=!matches!(request,Request::SessionControls);
                let mut sessions = Self::session_rows(access, None);
                // Older service frontends decode strict snapshots.
                if !matches!(request, Request::SessionCenterWithPointers) {
                    for row in &mut sessions {
                        if let Some(control) = &mut row.control { control.collaboration = None; }
                    }
                }
                if center {Ok(Response::SessionCenter{center:SessionCenter{picker:None,input:access.sessions.input_state(),desktop:access.sessions.desktop_status(None),sessions}})}
                else {Ok(Response::SessionControls{sessions})}
            },
            Request::StreamCenter {..} => anyhow::bail!("此命令需要已验证的串流会话"),
            Request::Collaboration {session,enabled} => {
                access.sessions.set_collaboration(&session, enabled)?;
                Ok(Response::Applied)
            }
            Request::PickedFiles {id, paths} => self.picked(access, id, paths),
            Request::SetLockPolicy{policy}=>{
                let mut active=self.active.lock().unwrap();
                self.store.edit(|book|{book.sharing.lock_after_stream=policy;Ok(())})?;
                active.lock_after_stream=policy;
                access.sessions.configure_lock_policy(policy);
                Ok(Response::Applied)
            },
            Request::LockDesktop=>{access.sessions.lock_desktop(None)?;Ok(Response::Applied)},
            Request::SetHostInput{policy}=>{
                let mut active=self.active.lock().unwrap();
                self.store.edit(|book| {book.sharing.host_input=policy;Ok(())})?;
                active.host_input=policy;
                access.sessions.configure_input_policy(policy);
                Ok(Response::Applied)
            },
            Request::PauseHostInput{paused}=>{
                access.sessions.pause_keyboard_mouse(paused);
                Ok(Response::Applied)
            },
            Request::AllViewOnly=>{
                access.sessions.all_view_only()?;
                Ok(Response::Applied)
            },
            Request::ClientInput {session, device, enabled} => {
                access.sessions.set_client_input(&session, device, enabled)?;
                Ok(Response::Applied)
            }
            Request::DisconnectClient {session} => {
                access.sessions.disconnect_client(&session)?;
                Ok(Response::Applied)
            }
            Request::SessionPermissions{session,input}=>{
                access.sessions.set_session_input(&session,input)?;
                Ok(Response::Applied)
            },
            Request::SessionQuality{session,update}=>{
                update.validate()?;
                access.sessions.set_session_quality(&session,update)?;
                Ok(Response::Applied)
            },
            Request::SessionDisplay{session,id}=>{
                access.sessions.set_session_display(&session,id)?;
                Ok(Response::Applied)
            },
            Request::SessionPushFiles{session,paths}=>{
                let selected=access.sessions.push_host_files(&session,paths)?;
                Ok(Response::FilesQueued{selected})
            },
            Request::ChatPoll{after_id}=>{
                let (messages, latest_id, latest_client_id) = access.sessions.chat.poll_since(after_id);
                let targets = access.sessions.chat_targets();
                Ok(Response::ChatMessages{messages, latest_id, latest_client_id, targets})
            },
            Request::ChatSend{session,text}=>{
                let message = access.sessions.send_chat_from_host(session.as_deref(), &text)?;
                Ok(Response::ChatSent{message})
            },
            Request::ChatClear=>{
                access.sessions.chat.clear();
                Ok(Response::Applied)
            },
            Request::Disconnect{session}=>{
                ensure!(access.sessions.sessions().iter().any(|(id,_)|id==&session),"{}", uu_i18n::format!("会话已经结束"));
                access.sessions.disconnect_session(&session);
                Ok(Response::Applied)
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{device_auth::PairingControl,device_trust::{PermissionDetails,TrustStore},shared_host::{Access,SessionGate}};
    #[tokio::test]
    async fn management_requires_a_current_grant_and_saving_detects_conflicting_writers() {
        let root=std::env::temp_dir().join(format!("eclipse-host-admin-{}",uuid::Uuid::new_v4()));
        let trust=TrustStore::open(root.join("host")).unwrap();
        let client=TrustStore::open(root.join("client")).unwrap().card("Generated client");
        trust.authorize(client.clone(),Permissions::VIEW).unwrap();
        let store=Store::open(root.join("host")).unwrap();
        let (sender,_)=mpsc::unbounded_channel();
        let access=Arc::new(Access {store:trust.clone(),name:"Generated host".into(),pairing:Arc::new(PairingControl::new(sender)),sessions:Arc::new(SessionGate::default())});
        let context=SessionContext{access,peer:client.id(),permissions:Permissions::VIEW,session_id:None,browser_share:None};
        let service=Service::new(store.clone(),Sharing::default(),||Ok(()));
        let Response::Snapshot{snapshot}=service.execute(&context,Request::Inspect).unwrap() else{panic!()};
        assert!(snapshot.server.is_none());
        assert!(service.execute(&context,Request::Save{revision:"0".repeat(64),settings:Sharing::default(),restart:true}).is_err());
        let manager=Permissions::VIEW.with_details(PermissionDetails{manage_server:true,..Default::default()});
        trust.authorize(client.clone(),manager).unwrap();
        let Response::Snapshot{snapshot}=service.execute(&context,Request::Inspect).unwrap() else{panic!()};
        let server=snapshot.server.unwrap();
        assert!(service.execute(&context,Request::Save{revision:server.revision.clone(),settings:Sharing::default(),restart:false}).is_err(),"remote clients must not mutate host settings");
        assert!(service.execute(&context,Request::SessionControls).is_err(),"remote clients must not enumerate or control sessions");
        assert!(service.execute(&context,Request::SessionPermissions{session:"generated".into(),input:InputPermissions::NONE}).is_err());
        assert!(service.execute(&context,Request::SessionQuality{session:"generated".into(),update:crate::native_quality::Update{fps:60,bitrate_kbps:Some(8_000),rate_control:None}}).is_err());
        assert!(service.execute(&context,Request::SessionDisplay{session:"generated".into(),id:0}).is_err());
        assert!(service.execute(&context,Request::Permissions{peer:client.id(),permissions:Permissions::VIEW}).is_err());
        assert!(service.execute(&context,Request::Disconnect{session:"generated".into()}).is_err());
        let lease=context.access.sessions.claim_named(&client.id(),"Generated client").unwrap();
        let control=crate::native_control::HostControl::new(false,None,None).await;
        context.access.sessions.attach_control(lease.id(),control);
        let Response::SessionControls{sessions}=service.execute_local_manager(&context.access,Request::SessionControls).unwrap() else{panic!()};
        assert_eq!(sessions.len(),1);assert_eq!(sessions[0].id,lease.id());
        assert!(service.execute_local_manager(&context.access,Request::SessionPermissions{session:lease.id().into(),input:InputPermissions::NONE}).is_ok());
        drop(lease);
        let mut changed=server.saved;changed.audio=false;
        changed.virtual_display_limit=1;
        changed.service_port=changed.service_port.saturating_sub(1);
        changed.ipv6_enabled=false;
        let initial=service.defaults();
        let switching=uuid::Uuid::new_v4().to_string();
        context.access.sessions.reserve_configuration_switch(&switching,false).unwrap();
        assert!(service.execute(&context,Request::Inspect).is_ok());
        assert!(service.execute_local_manager(&context.access,Request::Save{revision:server.revision.clone(),settings:changed.clone(),restart:false}).is_err());
        assert!(store.read().unwrap().sharing.audio,"switching must preserve the original host settings");
        context.access.sessions.reserve_configuration_switch(&switching,true).unwrap();
        assert!(matches!(service.execute_local_manager(&context.access,Request::Save{revision:server.revision.clone(),settings:changed.clone(),restart:false}).unwrap(),Response::Saved{restart:false}));
        assert!(!store.read().unwrap().sharing.audio);
        let live=service.defaults();
        assert!(!live.audio,"new media admissions must use the saved default without restarting the host");
        assert_eq!(live.virtual_display_limit,1);
        assert_eq!(live.service_port,initial.service_port,"a saved port must not claim the listener has moved");
        assert!(!store.read().unwrap().sharing.ipv6_enabled);
        assert!(live.ipv6_enabled,"a saved IPv6 setting must not claim the listener has changed before restart");
        assert!(initial.audio,"already admitted media retains its immutable settings");
        assert!(service.execute_local_manager(&context.access,Request::Save{revision:server.revision,settings:Sharing::default(),restart:false}).unwrap_err().to_string().contains("其它窗口"));
        let policy=crate::host_input::Policy{game_room:true,..Default::default()};
        for request in [Request::SessionCenter,Request::SetHostInput{policy},Request::SetLockPolicy{policy:crate::host_lock::Policy::Always},Request::LockDesktop,Request::PauseHostInput{paused:true},Request::AllViewOnly] {
            assert!(service.execute(&context,request).is_err(),"a network client cannot change host admission or local input priority");
        }
        service.execute_local_manager(&context.access,Request::SetHostInput{policy}).unwrap();
        assert_eq!(store.read().unwrap().sharing.host_input,policy);
        assert_eq!(context.access.sessions.input_state().policy,policy);
        service.execute_local_manager(&context.access,Request::SetLockPolicy{policy:crate::host_lock::Policy::Always}).unwrap();
        assert_eq!(store.read().unwrap().sharing.lock_after_stream,crate::host_lock::Policy::Always);
        let current=store.read().unwrap().sharing;
        service.execute_local_manager(&context.access,Request::Save{revision:revision(&current).unwrap(),settings:Sharing::default(),restart:false}).unwrap();
        assert_eq!(store.read().unwrap().sharing.host_input,policy,"an unrelated media draft cannot undo the control center policy");
        assert_eq!(store.read().unwrap().sharing.lock_after_stream,crate::host_lock::Policy::Always,"unrelated media saves preserve the live lock policy");
        trust.revoke(&client.id()).unwrap();
        assert!(service.execute(&context,Request::Inspect).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}

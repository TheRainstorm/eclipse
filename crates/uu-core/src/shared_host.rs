//! All listeners share authorization, session ownership and revocation.
use crate::{
    device_auth::PairingControl,
    device_trust::{Permissions, TrustStore},
};
use anyhow::{ensure, Context, Result};
use std::{collections::HashMap, sync::{Arc, Mutex}};
use tokio::sync::watch;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionControlSnapshot {
    pub input: crate::device_trust::InputPermissions,
    pub max_input: crate::device_trust::InputPermissions,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub display: Option<i32>,
    pub displays: Vec<crate::screen_control::RemoteScreen>,
    pub keyboard_mouse_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collaboration: Option<crate::host_input::Collaboration>,
    pub gamepads: usize,
    pub gamepad_error: Option<String>,
    pub quality_error: Option<String>,
    #[serde(default)]
    pub file_transfer_available: bool,
}

/// One running host per private configuration, including separate launcher
/// processes. This lock is independent of the short-lived store update lock.
pub struct HostOwner(std::fs::File);
impl HostOwner {
    pub fn claim(directory: &std::path::Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(directory.join("host.lock"))?;
        fs2::FileExt::try_lock_exclusive(&file)
            .context(uu_i18n::text("另一个窗口已开启本机共享，请在原窗口管理共享"))?;
        Ok(Self(file))
    }
}
impl Drop for HostOwner {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

#[derive(Clone)]
pub struct SessionContext {
    pub access: Arc<Access>,
    pub peer: String,
    pub permissions: Permissions,
    /// The authenticated session lease, independent of peer/device identity.
    pub session_id: Option<String>,
    pub browser_share: Option<crate::internet::account_client::BrowserShareProfile>,
}
struct Active { peer: String, temporary: bool, record: crate::connection_history::Record, stop: watch::Sender<bool>, status: crate::native::HostStatus, completed: Option<bool>, explicit_end: bool, exit_lock: Option<bool>, control: Option<Arc<crate::native_control::HostControl>>, input: crate::device_trust::InputPermissions, guest: bool, performance: Option<Arc<crate::native::host_performance::Session>> }
#[derive(Default)]
pub struct SessionGate {
    active: Mutex<HashMap<String, Active>>,
    configuration_switch: Mutex<Option<(String, std::time::Instant)>>,
    pub input: Arc<crate::input_ownership::Authority>,
    pub administration: Mutex<Option<Arc<crate::host_admin::Service>>>,
    pub history: crate::connection_history::History,
    pub(crate) desktop: crate::host_lock::State,
    pub(crate) privacy: crate::remote_privacy::Host,
    pub chat: crate::chat::HostStore,
}
impl SessionGate {
    pub fn with_history(path: std::path::PathBuf) -> Self {
        Self { history: crate::connection_history::History::open(path), ..Self::default() }
    }
    pub(crate) fn with_host_reports(config: &crate::Config, report_root: &std::path::Path) -> Self {
        let reports = crate::stream_performance::Store::new(report_root.join("stream-reports"));
        Self {
            history: crate::connection_history::History::open_with_reports(
                config.at("device-trust/connection-history.json"), Some(reports)),
            ..Self::default()
        }
    }
    pub(crate) fn performance(&self, id: &str) -> Option<Arc<crate::native::host_performance::Session>> {
        self.history.report_store()?;
        let mut sessions = self.active.lock().unwrap();
        let active = sessions.get_mut(id)?;
        let started = active.record.connected_at?;
        let uuid = uuid::Uuid::parse_str(&active.record.id).ok()?;
        let recording = active.performance.get_or_insert_with(|| {
            Arc::new(crate::native::host_performance::Session::new(uuid, active.record.name.clone(), started))
        });
        Some(recording.clone())
    }
    /// A device is announced once while any of its screens remain connected.
    /// Each screen retains its own history record and lifetime.
    pub fn connected(&self, id: &str) {
        let mut active = self.active.lock().unwrap();
        let Some(session) = active.get(id).filter(|s| s.record.connected_at.is_none() && !*s.stop.borrow()) else { return; };
        let peer = session.peer.clone();
        let notify = !active.values().any(|s| s.peer == peer && s.record.connected_at.is_some());
        self.history.connected(&mut active.get_mut(id).unwrap().record, notify);
        self.desktop.connected();
    }
    /// Reserve an idle host while its verified replacement is activated. Both
    /// admission and this reservation hold `active`, so a new stream cannot
    /// slip between the idle check and stopping the service.
    pub fn reserve_configuration_switch(&self, token: &str, release: bool) -> Result<()> {
        ensure!(uuid::Uuid::parse_str(token).is_ok(), "无效的服务切换凭据");
        let active = self.active.lock().unwrap();
        let mut reservation = self.configuration_switch.lock().unwrap();
        if reservation.as_ref().is_some_and(|(_, until)| *until <= std::time::Instant::now()) { *reservation = None; }
        if release {
            if reservation.as_ref().is_some_and(|(owner, _)| owner == token) { *reservation = None; }
            return Ok(());
        }
        ensure!(active.is_empty(), "当前仍有串流连接，请断开后再切换服务配置。");
        ensure!(!crate::virtual_display::Manager::shared().preparation_in_flight(), "虚拟显示器操作尚未完成，请稍后再切换服务配置。");
        ensure!(reservation.as_ref().is_none_or(|(owner, _)| owner == token), "另一个窗口正在切换服务配置，请稍后重试。");
        *reservation = Some((token.into(), std::time::Instant::now() + std::time::Duration::from_secs(120)));
        Ok(())
    }
    pub fn configuration_switching(&self) -> bool {
        self.configuration_switch.lock().unwrap().as_ref().is_some_and(|(_, until)| *until > std::time::Instant::now())
    }
    pub(crate) fn preparation_activity(&self, initial:Option<&str>)->u32 {
        self.active.lock().map(|sessions|sessions.iter().filter(|(id,active)| {
            !(Some(id.as_str())==initial && !*active.stop.borrow() && matches!(active.status,crate::native::HostStatus::Starting|crate::native::HostStatus::Preparing))
        }).count().try_into().unwrap_or(u32::MAX)).unwrap_or(u32::MAX)
    }
    /// Authenticated sessions have no fixed application count limit. Capture,
    /// encoder and transport admission failures remain local to each session.
    pub fn claim(self: &Arc<Self>, peer: &str) -> Result<SessionLease> {
        self.claim_named(peer, peer)
    }
    pub(crate) fn claim_named(self: &Arc<Self>, peer: &str, name: &str) -> Result<SessionLease> {
        let mut active = self.active.lock().unwrap();
        ensure!(!self.configuration_switching(), "服务正在切换配置，请稍后重新连接。");
        // This check shares the activity mutex with the preparation checkpoint:
        // either the new session is observed, or admission waits for the host's
        // accepted machine-wide setup transaction. Existing streams continue.
        anyhow::ensure!(!crate::virtual_display::Manager::shared().preparation_in_flight(),
            "{}",uu_i18n::text("源机正在准备虚拟副屏，请在准备完成后连接。"));
        if active.is_empty() { self.desktop.begin(); }
        let session = uuid::Uuid::new_v4().to_string();
        let (stop, receiver) = watch::channel(false);
        let record = self.history.begin(&session, peer, name);
        let guest=self.input.priority.policy().game_room;
        let input = if guest { crate::device_trust::InputPermissions::NONE } else { crate::device_trust::InputPermissions::ALL };
        active.insert(session.clone(), Active { peer: peer.into(), temporary: false, record, stop, status: crate::native::HostStatus::Starting, completed: None, explicit_end: false, exit_lock: None, control: None, input, guest, performance: None });
        Ok(SessionLease { gate: self.clone(), session, receiver,temporary:None })
    }
    pub fn disconnect(&self) {
        for active in self.active.lock().unwrap().values_mut() { active.explicit_end = true; active.stop.send_replace(true); }
    }
    pub fn revoke(&self, peer: &str) {
        for active in self.active.lock().unwrap().values().filter(|s| s.peer == peer) { active.stop.send_replace(true); }
    }
    pub fn active_peer(&self) -> Option<String> { self.active.lock().unwrap().values().next().map(|v| v.peer.clone()) }
    pub fn sessions(&self) -> Vec<(String, String)> {
        let mut sessions: Vec<_> = self.active.lock().unwrap().iter().map(|(id,s)| (id.clone(),s.peer.clone())).collect();
        sessions.sort(); sessions
    }
    pub fn details(&self) -> Vec<(String, String, crate::native::HostStatus)> {
        let mut sessions: Vec<_> = self.active.lock().unwrap().iter().map(|(id,s)| (id.clone(),s.peer.clone(),s.status.clone())).collect();
        sessions.sort_by(|a,b|a.0.cmp(&b.0)); sessions
    }
    pub(crate) fn driver_reinstall_captures(&self) -> Vec<(String, Option<String>)> {
        self.active.lock().unwrap().values().map(|session| {
            let interface = match session.status {
                crate::native::HostStatus::Streaming { .. } => session.control.as_ref()
                    .and_then(|control| control.stable_capture_monitor()).map(str::to_owned),
                _ => None,
            };
            (session.record.name.clone(), interface)
        }).collect()
    }
    pub(crate) fn attach_control(&self, session: &str, control: Arc<crate::native_control::HostControl>) {
        if let Some(active) = self.active.lock().unwrap().get_mut(session) {
            let input = active.input.intersection(control.max_input_permissions());
            let _ = control.set_input_permissions(input);
            if let Some(previous) = &active.control {
                control.resume_pointer_mode(previous);
            }
            control.set_server_managed(self.input.priority.policy().game_room);
            active.control = Some(control);
        }
    }
    /// Resolve a host-issued live media surface within this viewer's concurrent
    /// sessions. Session leases survive media restarts, surface IDs do not.
    pub(crate) fn drag_target(
        &self, source_id: &str, source_control: &crate::native_control::HostControl, surface: uuid::Uuid,
    ) -> Option<(Arc<crate::native_control::HostControl>, watch::Receiver<bool>, watch::Receiver<bool>)> {
        let sessions = self.active.lock().unwrap();
        let live = |session: &&Active| session.record.connected_at.is_some() && !*session.stop.borrow();
        let source = sessions.get(source_id).filter(live)?;
        if !std::ptr::eq(source.control.as_ref()?.as_ref(), source_control) { return None; }
        let target = sessions.values().filter(live).find(|s| {
            s.peer == source.peer && s.control.as_ref().is_some_and(|c| {
                !std::ptr::eq(c.as_ref(), source_control) && c.drag_surface_id() == Some(surface)
            })
        })?;
        Some((target.control.clone()?, source.stop.subscribe(), target.stop.subscribe()))
    }
    pub(crate) fn center_authority(&self, id: &str, peer: &str, source: Option<&crate::native_control::HostControl>) -> Result<bool> {
        let sessions = self.active.lock().unwrap();
        let current = sessions.get(id).filter(|s| s.peer == peer && !*s.stop.borrow() && s.record.connected_at.is_some())
            .context("会话已经结束")?;
        let control = current.control.as_deref().context("串流通路未就绪")?;
        ensure!(source.is_none_or(|source| std::ptr::eq(source, control)), "串流通路已经改变");
        let input = control.input_permissions();
        Ok(!current.guest && !current.temporary && (input.keyboard || input.mouse))
    }
    pub fn session_control_snapshot(&self, session: &str) -> Option<SessionControlSnapshot> {
        let (control, regular) = {
            let sessions = self.active.lock().unwrap();
            let active = sessions.get(session)?;
            (active.control.clone()?, !active.guest && !active.temporary && !*active.stop.borrow())
        };
        let mut snapshot = control.control_snapshot();
        if !regular { snapshot.collaboration = None; }
        Some(snapshot)
    }
    pub(crate) fn set_collaboration(&self, session: &str, enabled: bool) -> Result<()> {
        let sessions = self.active.lock().unwrap();
        let active = sessions.get(session).filter(|s| !*s.stop.borrow() && s.record.connected_at.is_some())
            .context("会话已经结束")?;
        ensure!(!active.guest && !active.temporary, "临时会话不能使用同屏协作");
        active.control.as_ref().context("串流通路未就绪")?.set_collaboration(enabled)
    }
    pub fn input_state(&self) -> crate::host_input::Snapshot { self.input.priority.snapshot() }
    pub(crate) fn guest(&self, id: &str) -> bool {self.active.lock().unwrap().get(id).is_some_and(|session|session.guest)}
    pub(crate) fn configure_input_policy(&self, policy: crate::host_input::Policy) {
        let active = self.active.lock().unwrap();
        self.input.priority.configure(policy);
        for control in active.values().filter_map(|session| session.control.as_ref()) { control.set_server_managed(policy.game_room); }
    }
    pub(crate) fn pause_keyboard_mouse(&self, paused: bool) { self.input.priority.pause(paused); }
    pub(crate) fn all_view_only(&self) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        for session in active.values_mut() {
            session.input = crate::device_trust::InputPermissions::NONE;
            if let Some(control) = &session.control { control.set_input_permissions(crate::device_trust::InputPermissions::NONE)?; }
        }
        Ok(())
    }
    pub fn set_session_input(&self, session: &str, input: crate::device_trust::InputPermissions) -> Result<()> {
        let mut active=self.active.lock().unwrap();
        let session=active.get_mut(session).context(uu_i18n::text("会话已经结束"))?;
        session.control.as_ref().context(uu_i18n::text("该会话尚未建立输入控制"))?.set_input_permissions(input)?;
        session.input=input;
        Ok(())
    }
    /// Resolve a client from a live session under the same lock as the
    /// operation. Display names and stale IDs are never authority.
    fn for_client(&self, anchor: &str, mut apply: impl FnMut(&mut Active) -> Result<()>) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        let peer = active.get(anchor).filter(|s| !*s.stop.borrow())
            .context(uu_i18n::text("会话已经结束"))?.peer.clone();
        for (id, session) in active.iter_mut() {
            if !*session.stop.borrow() && (id == anchor || (!peer.is_empty() && session.peer == peer)) {
                apply(session)?;
            }
        }
        Ok(())
    }
    pub(crate) fn set_client_input(&self, anchor: &str, device: crate::host_admin::InputDevice, enabled: bool) -> Result<()> {
        self.for_client(anchor, |session| {
            // Each display retains its independent authorization ceiling and
            // other input choices, including across a media restart.
            if let Some(control) = &session.control {
                let mut next = control.input_permissions();
                device.set(&mut next, enabled && device.enabled(control.max_input_permissions()));
                if next != control.input_permissions() {
                    control.set_input_permissions(next)?;
                }
            }
            device.set(&mut session.input, enabled);
            Ok(())
        })
    }
    pub(crate) fn disconnect_client(&self, anchor: &str) -> Result<()> {
        self.for_client(anchor, |session| {
            session.explicit_end = true;
            session.stop.send_replace(true);
            Ok(())
        })
    }
    pub fn set_session_quality(&self, session: &str, update: crate::native_quality::Update) -> Result<()> {
        let control = self.active.lock().unwrap().get(session).and_then(|active| active.control.clone())
            .context(uu_i18n::text("该会话尚未建立画质控制"))?;
        control.request_quality(update)
    }
    pub fn set_session_display(&self, session: &str, id: i32) -> Result<()> {
        let control = self.active.lock().unwrap().get(session).and_then(|active| active.control.clone())
            .context(uu_i18n::text("该会话尚未建立显示器控制"))?;
        control.select_display(id)
    }
    pub fn push_host_files(&self, session: &str, paths: Vec<std::path::PathBuf>) -> Result<usize> {
        let control = self.active.lock().unwrap().get(session).and_then(|active| active.control.clone())
            .context(uu_i18n::text("会话已经结束"))?;
        let selected=paths.len();
        control.push_host_files(paths)?;
        Ok(selected)
    }
    pub fn chat_targets(&self) -> Vec<crate::chat::ChatTarget> {
        let active = self.active.lock().unwrap();
        let mut seen_peers = std::collections::HashSet::new();
        let mut targets = Vec::new();
        let mut rows: Vec<_> = active.iter().collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        for (id, session) in rows {
            if *session.stop.borrow() || session.control.is_none() {
                continue;
            }
            let dedup_key = if session.peer.is_empty() { id.as_str() } else { session.peer.as_str() };
            if seen_peers.insert(dedup_key.to_owned()) {
                targets.push(crate::chat::ChatTarget {
                    session_id: id.clone(),
                    peer_name: session.record.name.clone(),
                });
            }
        }
        targets
    }
    pub fn send_chat_from_host(&self, target_session: Option<&str>, raw_text: &str) -> Result<crate::chat::ChatMessage> {
        let text = crate::chat::sanitize_message(raw_text)?;
        let (session_id, peer_name, controls): (String, String, Vec<Arc<crate::native_control::HostControl>>) = {
            let active = self.active.lock().unwrap();
            if let Some(id) = target_session.filter(|s| !s.is_empty()) {
                let target = active
                    .get(id)
                    .filter(|s| !*s.stop.borrow() && s.control.is_some())
                    .context(uu_i18n::text("目标会话已断开，无法发送消息"))?;
                let peer = target.peer.clone();
                let name = target.record.name.clone();
                let ctrls = active
                    .iter()
                    .filter(|(sid, s)| {
                        !*s.stop.borrow()
                            && (*sid == id || (!peer.is_empty() && s.peer == peer))
                    })
                    .filter_map(|(_, s)| s.control.clone())
                    .collect();
                (id.to_owned(), name, ctrls)
            } else {
                let mut rows: Vec<_> = active
                    .iter()
                    .filter(|(_, s)| !*s.stop.borrow() && s.control.is_some())
                    .collect();
                rows.sort_by(|a, b| a.0.cmp(b.0));
                let first = rows
                    .first()
                    .context(uu_i18n::text("当前没有已连接的控制端会话"))?;
                let id = first.0.clone();
                let name = first.1.record.name.clone();
                let ctrls = rows
                    .into_iter()
                    .filter_map(|(_, s)| s.control.clone())
                    .collect();
                (id, name, ctrls)
            }
        };
        ensure!(!controls.is_empty(), "{}", uu_i18n::text("当前没有可用的消息通道"));
        let msg = self.chat.push_host_message(session_id, peer_name, text);
        let mut delivered = 0usize;
        for ctrl in controls {
            if ctrl.send_chat_message(&msg).is_ok() {
                delivered += 1;
            }
        }
        ensure!(delivered > 0, "{}", uu_i18n::text("消息通道暂未就绪，请稍后重试"));
        Ok(msg)
    }
    pub(crate) fn configure_lock_policy(&self, policy: crate::host_lock::Policy) { self.desktop.configure(policy); }
    pub(crate) fn privacy_permission(&self, id: &str, peer: &str, may_manage: bool) -> Option<bool> {
        let sessions = self.active.lock().unwrap();
        let active = sessions.get(id)?;
        if active.peer != peer || *active.stop.borrow() { return None; }
        Some(may_manage && active.record.connected_at.is_some() && active.control.as_ref().is_some_and(|c| c.keyboard_allowed()))
    }
    pub(crate) fn desktop_status(&self, id: Option<&str>) -> Option<crate::host_lock::Status> {
        let active = self.active.lock().unwrap();
        let allowed = id.is_none() || id.and_then(|id|active.get(id)).and_then(|s|s.control.as_ref())
            .is_some_and(|control|control.keyboard_allowed());
        self.desktop.status(active.len(), allowed)
    }
    pub(crate) fn desktop_currently_locked(&self) -> Option<bool> {
        self.desktop.currently_locked()
    }
    pub(crate) fn lock_desktop(&self, id: Option<&str>) -> Result<()> {
        let active = self.active.lock().unwrap();
        if let Some(id) = id {
            let session = active.get(id).context("会话已经结束")?;
            ensure!(session.record.connected_at.is_some() && session.control.as_ref().is_some_and(|c|c.keyboard_allowed()),
                "当前会话没有锁定远端的权限");
        }
        self.desktop.lock_now()
    }
    #[cfg(test)]
    pub(crate) fn explicit_session_end(&self,id:&str)->bool {self.active.lock().unwrap().get(id).is_some_and(|a|a.explicit_end)}
    pub(crate) fn session_ending(&self, id: &str, exit_lock: Option<bool>) {
        if let Some(active) = self.active.lock().unwrap().get_mut(id) {
            active.explicit_end = true;
            if active.record.connected_at.is_some() && !*active.stop.borrow()
                && active.control.as_ref().is_some_and(|control| control.keyboard_allowed())
            {
                active.exit_lock = exit_lock;
            }
        }
    }
    pub(crate) fn expire_desktop_lock(&self, shutdown: bool) {
        let active = self.active.lock().unwrap();
        if active.is_empty() { self.desktop.expire(std::time::Instant::now(), shutdown); }
    }
    pub fn disconnect_session(&self, id: &str) {
        if let Some(active) = self.active.lock().unwrap().get_mut(id) { active.explicit_end = true; active.stop.send_replace(true); }
    }
}
pub struct SessionLease { gate: Arc<SessionGate>, session: String, receiver: watch::Receiver<bool>,temporary:Option<crate::device_auth::TemporaryGrant> }
impl SessionLease {
    pub fn id(&self)->&str {&self.session}
    pub fn cancel(&self) { if let Some(active) = self.gate.active.lock().unwrap().get(&self.session) { active.stop.send_replace(true); } }
    pub fn stopped(&self) -> watch::Receiver<bool> { self.receiver.clone() }
    pub fn source(&self, source: crate::connection_history::Source, address: Option<std::net::IpAddr>) {
        if let Some(active) = self.gate.active.lock().unwrap().get_mut(&self.session) {
            self.gate.history.source(&mut active.record, source, address);
        }
    }
    pub fn finish(&self, successful: bool) {
        if let Some(active) = self.gate.active.lock().unwrap().get_mut(&self.session) { active.completed = Some(successful); }
    }
    pub fn progress(&self, status: crate::native::HostStatus) {
        if matches!(status, crate::native::HostStatus::Streaming { .. }) { self.gate.connected(&self.session); }
        if let Some(active)=self.gate.active.lock().unwrap().get_mut(&self.session) {active.status=status;}
    }
}
impl Drop for SessionLease { fn drop(&mut self) {
    let mut sessions = self.gate.active.lock().unwrap();
    let report=if let Some(mut active) = sessions.remove(&self.session) {
        let successful = active.completed.unwrap_or(active.record.connected_at.is_some());
        self.gate.history.end(&mut active.record, successful);
        if sessions.is_empty() { self.gate.desktop.end(active.explicit_end, active.exit_lock, std::time::Instant::now()); }
        active.performance.map(|p|(active.peer,p))
    }else{None};
    drop(sessions);
    if let Some((peer,recording))=report {
        if let Some(report)=recording.finish() {self.gate.history.save_report(peer,report);}
    }
    self.gate.privacy.release(&self.session);
} }
#[derive(Clone)]
pub struct Access {
    pub store: TrustStore,
    pub name: String,
    pub pairing: Arc<PairingControl>,
    pub sessions: Arc<SessionGate>,
}
impl Access {
    /// Local owner operation. The contact locates this device and the existing
    /// pairing dialogue still requires a separate local approval.
    pub fn begin_mesh_pairing(&self, seeds: &[crate::internet::community::mesh::Point]) -> Result<String> {
        use crate::internet::community::{mesh, Contact};
        let hints = mesh::contact_hints(self.store.directory(), seeds);
        let code = Contact::create_mesh(&self.store, &self.name, &hints)?.encode()?;
        self.pairing.open();
        Ok(code)
    }

    pub fn peer_permissions(&self,peer:&str)->Result<Option<(crate::device_trust::PublicDevice,Permissions)>> {
        if let Some(record)=self.pairing.temporary_peer(peer) {return Ok(Some(record));}
        Ok(self.store.peer(peer)?.filter(|r|!r.revoked).and_then(|r|r.inbound.map(|p|(r.device,p))))
    }
    pub fn set_permissions(&self,peer:&str,permissions:Permissions)->Result<()> {
        permissions.validate()?;
        if self.pairing.revoke_temporary(peer) {
            self.sessions.revoke(peer);
            return Ok(());
        }
        let record=self.store.peer(peer)?.context(uu_i18n::text("设备授权不存在"))?;
        ensure!(!record.revoked && record.inbound.is_some(),"{}", uu_i18n::format!("设备授权已撤销"));
        self.store.authorize(record.device,permissions)?;
        self.sessions.revoke(peer);
        Ok(())
    }
    pub fn revoke(&self, peer: &str) -> Result<()> {
        let temporary=self.pairing.revoke_temporary(peer);
        if self.store.peer(peer)?.is_some() {self.store.revoke(peer)?;}
        else {ensure!(temporary,"{}", uu_i18n::format!("设备授权不存在"));}
        self.sessions.revoke(peer);
        Ok(())
    }
    pub fn claim(&self, peer: &str) -> Result<SessionLease> {
        let record = self.store.peer(peer)?.context(uu_i18n::text("控制端尚未配对"))?;
        ensure!(
            !record.revoked && record.inbound.is_some(),
            "{}", uu_i18n::format!("控制端授权已经撤销"));
        self.sessions.claim_named(peer, &record.device.name)
    }
    pub(crate) fn claim_authenticated(&self,authorized:&mut crate::device_auth::AuthenticatedPeer)->Result<SessionLease> {
        if let Some(temporary)=authorized.temporary.take() {
            ensure!(self.pairing.valid_temporary(&temporary.probe()),"{}", uu_i18n::format!("临时授权已结束"));
            let mut lease=self.sessions.claim_named(&authorized.device.id(), &authorized.device.name)?;
            if let Some(active) = self.sessions.active.lock().unwrap().get_mut(lease.id()) {
                active.temporary = true;
            }
            lease.temporary=Some(temporary);
            Ok(lease)
        }else{self.claim(&authorized.device.id())}
    }
    /// A separate process can revoke a grant. Poll only the small private
    /// authorization record, never run this work on the media packet path.
    pub fn cancellation(
        &self,
        lease: &SessionLease,
        peer: &str,
        permission: Option<Permissions>,
        mut application: watch::Receiver<bool>,
    ) -> Cancellation {
        let (stop, receiver) = watch::channel(false);
        let mut session = lease.stopped();
        let access = self.clone();
        let temporary=lease.temporary.as_ref().map(|grant|grant.probe());
        let peer = peer.to_owned();
        let task = tokio::spawn(async move {
            let mut timer = tokio::time::interval(std::time::Duration::from_millis(250));
            loop {
                if *application.borrow() || *session.borrow() {
                    break;
                }
                tokio::select! {
                    _=application.changed()=>break,
                    _=session.changed()=>break,
                    _=timer.tick()=>{
                        if let Some(probe)=&temporary {
                            if !access.pairing.valid_temporary(probe) {break;}
                            if permission.is_some() && access.peer_permissions(&peer).ok().flatten().map(|(_,p)|p)!=permission {break;}
                        }else if permission.is_some() && access.store.peer(&peer).ok().flatten().and_then(|p|p.inbound)!=permission {break;}
                    }
                }
            }
            stop.send_replace(true);
        });
        Cancellation { receiver, task }
    }
}
pub struct Cancellation {
    pub receiver: watch::Receiver<bool>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Cancellation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_one_host_owns_a_configuration_until_shutdown_finishes() {
        let root =
            std::env::temp_dir().join(format!("eclipse-host-owner-{}", uuid::Uuid::new_v4()));
        let owner = HostOwner::claim(&root).unwrap();
        assert!(HostOwner::claim(&root).is_err());
        drop(owner);
        let next = HostOwner::claim(&root).unwrap();
        drop(next);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn sessions_have_no_fixed_count_limit_and_revocation_is_scoped_until_cleanup() {
        let gate = Arc::new(SessionGate::default());
        let a = gate.claim("a").unwrap();
        let b = gate.claim("b").unwrap();
        let others: Vec<_> = (0..8).map(|_| gate.claim("other").unwrap()).collect();
        assert_eq!(gate.sessions().len(), 10);
        gate.revoke("a");
        assert!(*a.receiver.borrow()); assert!(!*b.receiver.borrow());
        assert_eq!(gate.sessions().len(), 10, "cancellation retains ownership until cleanup");
        let e = gate.claim("e").unwrap();
        drop(a);
        assert_eq!(gate.sessions().len(), 10);
        gate.disconnect_session(&b.session);
        assert!(*b.receiver.borrow()); assert!(!*e.receiver.borrow());
        gate.disconnect();
        for lease in others.iter().chain([&b,&e]) { assert!(*lease.receiver.borrow()); }
        drop((b,others,e)); assert!(gate.sessions().is_empty());
    }
    #[test]
    fn preparation_exempts_only_the_exact_pending_connection_never_streaming_or_other_sessions() {
        let gate=Arc::new(SessionGate::default());
        let initial=gate.claim("same-peer").unwrap();
        assert_eq!(gate.preparation_activity(Some(initial.id())),0);
        assert_eq!(gate.preparation_activity(None),1);
        assert_eq!(gate.preparation_activity(Some("unknown")),1);
        initial.progress(crate::native::HostStatus::Preparing);
        assert_eq!(gate.preparation_activity(Some(initial.id())),0);
        let parallel=gate.claim("same-peer").unwrap();
        assert_eq!(gate.preparation_activity(Some(initial.id())),1);
        drop(parallel);
        initial.progress(crate::native::HostStatus::Streaming {width:1920,height:1080,fps:60,audio:"off".into(),encoder:"fake".into()});
        assert_eq!(gate.preparation_activity(Some(initial.id())),1);
        drop(initial);assert_eq!(gate.preparation_activity(None),0);
    }

    #[test]
    fn a_cancelled_initial_connection_is_not_exempt_from_idle_admission() {
        let gate=Arc::new(SessionGate::default());let initial=gate.claim("peer").unwrap();
        assert_eq!(gate.preparation_activity(Some(initial.id())),0);
        initial.cancel();assert_eq!(gate.preparation_activity(Some(initial.id())),1);
        drop(initial);assert_eq!(gate.preparation_activity(None),0);
    }
    #[test]
    fn configuration_switch_reserves_only_idle_hosts_and_releases_exact_reservation() {
        let gate = Arc::new(SessionGate::default());
        let first = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        let stream = gate.claim("peer").unwrap();
        assert!(gate.reserve_configuration_switch(&first, false).is_err());
        assert!(!*stream.stopped().borrow());
        drop(stream);
        gate.reserve_configuration_switch(&first, false).unwrap();
        assert!(gate.claim("new peer").is_err());
        assert!(gate.reserve_configuration_switch(&other, false).is_err());
        gate.reserve_configuration_switch(&other, true).unwrap();
        assert!(gate.configuration_switching());
        gate.reserve_configuration_switch(&first, true).unwrap();
        assert!(gate.claim("new peer").is_ok());
        gate.reserve_configuration_switch(&first, false).unwrap();
        gate.configuration_switch.lock().unwrap().as_mut().unwrap().1 = std::time::Instant::now();
        assert!(gate.claim("after interrupted updater expires").is_ok());
    }

}

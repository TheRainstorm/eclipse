use super::{Status, SystemAction, SystemActionCapabilities};
use anyhow::{ensure, Context, Result};
use std::{
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

pub(crate) enum Command {
    Lock(u64),
    SystemAction(u64, SystemAction),
}
pub struct Completion {
    pub disconnect: bool,
    pub error: Option<String>,
}
pub struct ActionCompletion {
    pub action: SystemAction,
    pub error: Option<String>,
}
struct Pending {
    id: u64,
    disconnect: bool,
    since: Instant,
}
struct PendingAction {
    id: u64,
    action: SystemAction,
    since: Instant,
}
#[derive(Default)]
struct State {
    channel: Option<Weak<webrtc::data_channel::RTCDataChannel>>,
    status: Option<Status>,
    currently_locked: Option<bool>,
    exit_lock_supported: bool,
    exit_lock: Option<bool>,
    reconnecting: bool,
    sender: Option<mpsc::Sender<Command>>,
    next: u64,
    pending: Option<Pending>,
    result: Option<Completion>,
    system_actions: Option<SystemActionCapabilities>,
    pending_action: Option<PendingAction>,
    action_result: Option<ActionCompletion>,
    ended: Option<oneshot::Sender<()>>,
}
impl State {
    fn permitted_exit_lock(&self) -> Option<bool> {
        self.exit_lock.filter(|_| self.exit_lock_supported
            && self.status.as_ref().is_some_and(|s| s.can_lock && s.originally_locked.is_some()))
    }
}
#[derive(Default)]
pub struct Client(Mutex<State>);
impl Client {
    pub fn status(&self) -> Option<Status> {
        self.0.lock().unwrap().status.clone()
    }
    /// Returns the live remote lock state when advertised by the host, falling
    /// back to `status.originally_locked` for older hosts.
    pub fn is_locked_now(&self) -> Option<bool> {
        let state = self.0.lock().unwrap();
        state
            .currently_locked
            .or_else(|| state.status.as_ref().and_then(|s| s.originally_locked))
    }
    pub fn exit_lock_supported(&self) -> bool {
        self.0.lock().unwrap().exit_lock_supported
    }
    pub fn exit_lock_override(&self) -> Option<bool> {
        self.0.lock().unwrap().exit_lock
    }
    pub fn set_exit_lock(&self, enabled: bool) {
        self.prefer_exit_lock(Some(enabled));
    }
    pub fn prefer_exit_lock(&self, choice: Option<bool>) {
        self.0.lock().unwrap().exit_lock = choice;
    }
    pub fn reconnecting(&self, reconnecting: bool) {
        self.0.lock().unwrap().reconnecting = reconnecting;
    }
    pub fn busy(&self) -> bool {
        self.0.lock().unwrap().pending.is_some()
    }
    pub fn system_actions(&self) -> Option<SystemActionCapabilities> {
        self.0.lock().unwrap().system_actions
    }
    pub fn action_busy(&self) -> bool {
        self.0.lock().unwrap().pending_action.is_some()
    }
    pub fn request_system_action(&self, action: SystemAction) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        let caps = state
            .system_actions
            .context(uu_i18n::text("请更新远端主机以使用此系统操作"))?;
        let allowed = if action.requires_manage() {
            caps.power
        } else {
            caps.sas
        };
        ensure!(allowed, "{}", uu_i18n::text("当前会话无权执行此系统操作"));
        ensure!(
            state.pending_action.is_none(),
            "{}",
            uu_i18n::text("正在等待远端确认系统操作")
        );
        state.next += 1;
        let id = state.next;
        state
            .sender
            .as_ref()
            .context("控制通道未连接")?
            .try_send(Command::SystemAction(id, action))
            .context("系统操作请求未发送")?;
        state.pending_action = Some(PendingAction {
            id,
            action,
            since: Instant::now(),
        });
        state.action_result = None;
        Ok(())
    }
    pub fn take_action_result(&self) -> Option<ActionCompletion> {
        let mut state = self.0.lock().unwrap();
        if state
            .pending_action
            .as_ref()
            .is_some_and(|p| p.since.elapsed() >= Duration::from_secs(6))
        {
            let pending = state.pending_action.take().unwrap();
            state.action_result = Some(ActionCompletion {
                action: pending.action,
                error: Some(uu_i18n::text("远端系统操作结果未确认，请检查主机状态").into()),
            });
        }
        state.action_result.take()
    }
    pub fn lock(&self, disconnect: bool) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        ensure!(
            state.status.as_ref().is_some_and(|s| s.can_lock),
            "{}",
            uu_i18n::text("当前会话没有锁定远端的权限")
        );
        ensure!(
            state.pending.is_none(),
            "{}",
            uu_i18n::text("正在等待远端确认锁屏")
        );
        state.next += 1;
        let id = state.next;
        state
            .sender
            .as_ref()
            .context("锁屏通路未连接")?
            .try_send(Command::Lock(id))
            .context("锁屏请求未发送")?;
        state.pending = Some(Pending {
            id,
            disconnect,
            since: Instant::now(),
        });
        state.result = None;
        Ok(())
    }
    pub fn take_result(&self) -> Option<Completion> {
        let mut state = self.0.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|p| p.since.elapsed() >= Duration::from_secs(6))
        {
            state.pending = None;
            state.result = Some(Completion {
                disconnect: false,
                error: Some(uu_i18n::text("远端锁屏结果未确认，请检查主机；当前串流已保留").into()),
            });
        }
        state.result.take()
    }
    pub(crate) fn attach(
        &self,
        channel: &Arc<webrtc::data_channel::RTCDataChannel>,
    ) -> mpsc::Receiver<Command> {
        let (sender, receiver) = mpsc::channel(4);
        let mut state = self.0.lock().unwrap();
        state.channel = Some(Arc::downgrade(channel));
        state.status = None;
        state.currently_locked = None;
        state.exit_lock_supported = false;
        state.sender = Some(sender);
        state.pending = None;
        state.result = None;
        state.system_actions = None;
        state.pending_action = None;
        state.action_result = None;
        state.ended = None;
        receiver
    }
    pub(crate) fn status_received(&self, status: Status) {
        self.0.lock().unwrap().status = Some(status);
    }
    pub(crate) fn current_lock_received(&self, locked: bool) {
        self.0.lock().unwrap().currently_locked = Some(locked);
    }
    pub(crate) fn exit_lock_advertised(&self) {
        self.0.lock().unwrap().exit_lock_supported = true;
    }
    pub(crate) fn system_actions_received(&self, capabilities: SystemActionCapabilities) {
        self.0.lock().unwrap().system_actions = Some(capabilities);
    }
    pub(crate) fn system_action_done(&self, id: u64, error: Option<String>) {
        let mut state = self.0.lock().unwrap();
        if !state.pending_action.as_ref().is_some_and(|p| p.id == id) {
            return;
        }
        let pending = state.pending_action.take().unwrap();
        state.action_result = Some(ActionCompletion {
            action: pending.action,
            error,
        });
    }
    pub(crate) fn locked(&self, id: u64, error: Option<String>) {
        let mut state = self.0.lock().unwrap();
        if !state.pending.as_ref().is_some_and(|p| p.id == id) {
            return;
        }
        let pending = state.pending.take().unwrap();
        state.result = Some(Completion {
            disconnect: pending.disconnect && error.is_none(),
            error,
        });
    }
    pub(crate) fn ended(&self) {
        if let Some(done) = self.0.lock().unwrap().ended.take() {
            let _ = done.send(());
        }
    }
    pub(crate) fn retire(&self) {
        let mut state = self.0.lock().unwrap();
        state.channel = None;
        state.status = None;
        state.currently_locked = None;
        state.exit_lock_supported = false;
        state.system_actions = None;
        state.sender = None;
        state.ended = None;
    }
    /// Drive this alongside the still-live viewer future. Unsupported or failed
    /// peers use the host's conservative disconnect grace instead.
    pub(crate) async fn ending(&self) {
        let (receiver, channel, exit_lock) = {
            let mut state = self.0.lock().unwrap();
            if state.status.is_none() || state.reconnecting {
                return;
            }
            let (send, receive) = oneshot::channel();
            let Some(channel) = state.channel.as_ref().and_then(Weak::upgrade) else {
                return;
            };
            state.ended = Some(send);
            (receive, channel, state.permitted_exit_lock())
        };
        let _ = tokio::time::timeout(Duration::from_millis(600), async {
            crate::native_control::send_session_ending(&channel, exit_lock).await?;
            receiver.await.context("会话退出确认丢失")
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_lock::Policy;
    #[test]
    fn client_waits_for_matching_confirmation_and_keeps_connection_on_error() {
        let client = Client::default();
        // The queue test does not create a peer or touch a real workstation.
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        {
            let mut state = client.0.lock().unwrap();
            state.sender = Some(sender);
            state.status = Some(Status {
                policy: Policy::Restore,
                originally_locked: Some(true),
                sessions: 1,
                can_lock: true,
                error: None,
            });
        }
        client.lock(true).unwrap();
        assert!(client.busy());
        let Command::Lock(id) = receiver.try_recv().unwrap() else {
            panic!("expected lock command");
        };
        client.locked(id + 1, None);
        assert!(client.take_result().is_none());
        client.locked(id, Some("failure".into()));
        let result = client.take_result().unwrap();
        assert!(!result.disconnect);
        assert!(result.error.is_some());
        client.lock(true).unwrap();
        let Command::Lock(id) = receiver.try_recv().unwrap() else {
            panic!("expected lock command");
        };
        client.locked(id, None);
        assert!(client.take_result().unwrap().disconnect);
    }
    #[test]
    fn system_actions_enforce_capabilities_and_match_confirmations() {
        let client = Client::default();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
        client.0.lock().unwrap().sender = Some(sender);
        assert!(client.request_system_action(SystemAction::SendSas).is_err());

        client.system_actions_received(SystemActionCapabilities {
            sas: true,
            power: false,
        });
        assert!(client.request_system_action(SystemAction::Reboot).is_err());
        client.request_system_action(SystemAction::SendSas).unwrap();
        assert!(client.action_busy());
        assert!(client.request_system_action(SystemAction::SendSas).is_err());
        let Command::SystemAction(id, action) = receiver.try_recv().unwrap() else {
            panic!("expected system action command");
        };
        assert_eq!(action, SystemAction::SendSas);
        client.system_action_done(id + 1, None);
        assert!(client.take_action_result().is_none());
        client.system_action_done(id, None);
        let done = client.take_action_result().unwrap();
        assert_eq!(done.action, SystemAction::SendSas);
        assert!(done.error.is_none());
        assert!(!client.action_busy());

        client.system_actions_received(SystemActionCapabilities {
            sas: true,
            power: true,
        });
        client.request_system_action(SystemAction::Reboot).unwrap();
        let Command::SystemAction(id, action) = receiver.try_recv().unwrap() else {
            panic!("expected reboot command");
        };
        assert_eq!(action, SystemAction::Reboot);
        client.system_action_done(id, Some("denied".into()));
        let done = client.take_action_result().unwrap();
        assert_eq!(done.action, SystemAction::Reboot);
        assert_eq!(done.error.as_deref(), Some("denied"));
    }
    #[test]
    fn profile_exit_choice_only_reaches_a_capable_authorized_host_with_known_initial_state() {
        let client = Client::default();
        client.prefer_exit_lock(Some(false));
        let mut state = client.0.lock().unwrap();
        state.exit_lock_supported = true;
        assert_eq!(state.permitted_exit_lock(), None);
        state.status = Some(Status { policy: Policy::Always, originally_locked: Some(true),
            sessions: 1, can_lock: false, error: None });
        assert_eq!(state.permitted_exit_lock(), None);
        state.status.as_mut().unwrap().can_lock = true;
        assert_eq!(state.permitted_exit_lock(), Some(false));
        state.status.as_mut().unwrap().originally_locked = None;
        assert_eq!(state.permitted_exit_lock(), None);
    }
    #[test]
    fn unknown_lock_result_does_not_close_the_stream() {
        let client = Client::default();
        client.0.lock().unwrap().pending = Some(Pending {
            id: 1,
            disconnect: true,
            since: Instant::now() - Duration::from_secs(7),
        });
        let result = client.take_result().unwrap();
        assert!(!result.disconnect);
        assert!(result.error.is_some());
        assert!(!client.busy());
    }
}

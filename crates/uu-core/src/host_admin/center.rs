//! Session-scoped remote controls. No generic administrator request, local
//! pathname, persistent grant or executable can be sent through this protocol.
use super::{InputDevice, Response, Service, SessionCenter};
use crate::{
    native_control::HostControl,
    shared_host::{Access, SessionContext},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Inspect,
    Input {
        session: String,
        device: InputDevice,
        enabled: bool,
    },
    Disconnect {
        session: String,
    },
    GameRoom {
        enabled: bool,
    },
    AllViewOnly,
    Collaboration {
        session: String,
        enabled: bool,
    },
    Pick {
        session: String,
        folder: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub center: SessionCenter,
    pub can_manage: bool,
    pub can_send: bool,
}

pub type Reply = std::result::Result<View, String>;
pub type Receiver = oneshot::Receiver<Reply>;

/// Only the initiating window consumes the result. A periodic inspection
/// cannot replace another settings page's response, or replay a mutation.
#[derive(Default)]
pub struct Channel {
    pub(crate) supported: AtomicBool,
    pending: Mutex<Option<(u64, oneshot::Sender<Reply>)>>,
}
impl Channel {
    pub fn supported(&self) -> bool {
        self.supported.load(Ordering::Acquire)
    }
    pub(super) fn retire(&self) {
        self.supported.store(false, Ordering::Release);
        self.pending.lock().unwrap().take();
    }
    pub(super) fn receive(&self, id: u64, response: &Response) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if !pending.as_ref().is_some_and(|(key, _)| *key == id) {
            return false;
        }
        let (_, sender) = pending.take().unwrap();
        let _ = sender.send(match response {
            Response::StreamCenter { view } => Ok(view.clone()),
            Response::Error { message } => Err(message.clone()),
            _ => Err("远端没有返回会话中心状态".into()),
        });
        true
    }
}
impl super::Client {
    pub fn request_center(&self, command: Command) -> Result<Receiver> {
        let mut pending = self.center.pending.lock().unwrap();
        ensure!(self.center.supported(), "远端未提供会话中心，请更新被控端");
        ensure!(
            pending
                .as_ref()
                .is_none_or(|(_, sender)| sender.is_closed()),
            "正在等待远端会话中心"
        );
        let (tx, rx) = oneshot::channel();
        let id = self.request(super::Request::StreamCenter { command })?;
        *pending = Some((id, tx));
        Ok(rx)
    }
}

/// Local GUI work, not a capability to name files from a remote client.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Picker {
    pub id: Uuid,
    pub recipient: String,
    pub folder: bool,
}

struct Pending {
    picker: Picker,
    source: String,
    peer: String,
    target: String,
    expires: Instant,
    delivered: bool,
}
#[derive(Default)]
pub(super) struct Dialogs {
    last_poll: Option<Instant>,
    pending: Option<Pending>,
}

impl Service {
    pub(crate) fn stream_center(
        &self,
        context: &SessionContext,
        control: &HostControl,
        command: Command,
    ) -> Result<Response> {
        let id = context
            .session_id
            .as_deref()
            .context("当前连接没有活动会话")?;
        let access = &context.access;
        ensure!(context.browser_share.is_none(), "分享链接不能管理会话");
        let current = Self::grant(context)?;
        let role = || -> Result<(bool, bool)> {
            let regular = access
                .sessions
                .center_authority(id, &context.peer, Some(control))?;
            let initial = context.permissions.details();
            let grant = current.details();
            let manage = regular && initial.manage_server && grant.manage_server;
            Ok((
                manage,
                manage && initial.file_transfer && grant.file_transfer,
            ))
        };
        let (manage, send) = role()?;
        if !matches!(command, Command::Inspect) {
            ensure!(manage, "当前会话仅可查看，请在被控端检查管理和输入权限");
            ensure!(
                !access.sessions.configuration_switching(),
                "服务正在切换配置，请稍后重试"
            );
        }
        match command {
            Command::Inspect => {}
            Command::Input {
                session,
                device,
                enabled,
            } => access
                .sessions
                .set_client_input(&session, device, enabled)?,
            Command::Disconnect { session } => access.sessions.disconnect_client(&session)?,
            Command::AllViewOnly => access.sessions.all_view_only()?,
            Command::Collaboration { session, enabled } => {
                ensure!(control.viewer_collaboration(), "客户端未启用协作支持");
                access.sessions.set_collaboration(&session, enabled)?;
            }
            Command::GameRoom { enabled } => {
                // Do not overwrite the host's independent local-priority choices.
                let mut active = self.active.lock().unwrap();
                self.store.edit(|book| {
                    book.sharing.host_input.game_room = enabled;
                    Ok(())
                })?;
                active.host_input.game_room = enabled;
                access.sessions.configure_input_policy(active.host_input);
            }
            Command::Pick { session, folder } => {
                ensure!(send, "当前连接没有文件传输权限");
                let target = Self::session_rows(access, None)
                    .into_iter()
                    .find(|row| {
                        row.id == session
                            && row
                                .control
                                .as_ref()
                                .is_some_and(|c| c.file_transfer_available)
                    })
                    .context("接收会话已结束或文件通道未就绪")?;
                let mut dialogs = self.dialogs.lock().unwrap();
                ensure!(
                    dialogs
                        .last_poll
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(5)),
                    "请在远端打开 Eclipse 或保留托盘程序，以便在用户桌面选择文件"
                );
                ensure!(
                    dialogs
                        .pending
                        .as_ref()
                        .is_none_or(|job| job.expires <= Instant::now()),
                    "远端已有文件选择窗口"
                );
                dialogs.pending = Some(Pending {
                    picker: Picker {
                        id: Uuid::new_v4(),
                        recipient: target.name,
                        folder,
                    },
                    source: id.into(),
                    peer: context.peer.clone(),
                    target: session,
                    expires: Instant::now() + Duration::from_secs(5),
                    delivered: false,
                });
            }
        }
        let (can_manage, can_send) = role()?;
        // Only the selected output is relevant in the remote overview.
        // The full host catalog, lock state and local picker stay local.
        let mut sessions = Self::session_rows(access, (!can_manage).then_some(&context.peer));
        let pointers = control.viewer_collaboration();
        for row in &mut sessions {
            row.permissions = crate::device_trust::Permissions::VIEW;
            if let Some(control) = &mut row.control {
                control
                    .displays
                    .retain(|screen| Some(screen.id) == control.display);
                control.gamepad_error = None;
                if !pointers { control.collaboration = None; }
                control.quality_error = None;
            }
        }
        let center = SessionCenter {
            sessions,
            input: access.sessions.input_state(),
            desktop: None,
            picker: None,
        };
        Ok(Response::StreamCenter {
            view: View {
                center,
                can_manage,
                can_send,
            },
        })
    }

    /// A GUI running as the host user, including one in the tray, owns the
    /// dialog. It is never opened by the privileged Windows media process.
    pub fn take_picker(&self, access: &Access) -> Option<Picker> {
        let mut dialogs = self.dialogs.lock().unwrap();
        dialogs.last_poll = Some(Instant::now());
        let job = dialogs.pending.as_mut()?;
        if job.expires <= Instant::now() {
            dialogs.pending = None;
            return None;
        }
        if job.delivered {
            return None;
        }
        if !access
            .sessions
            .center_authority(&job.source, &job.peer, None)
            .unwrap_or(false)
            || !access
                .sessions
                .session_control_snapshot(&job.target)
                .is_some_and(|s| s.file_transfer_available)
        {
            dialogs.pending = None;
            return None;
        }
        job.delivered = true;
        job.expires = Instant::now() + Duration::from_secs(300);
        Some(job.picker.clone())
    }

    pub(super) fn picked(
        &self,
        access: &Access,
        id: Uuid,
        paths: Vec<PathBuf>,
    ) -> Result<Response> {
        let job = {
            let mut dialogs = self.dialogs.lock().unwrap();
            ensure!(
                dialogs
                    .pending
                    .as_ref()
                    .is_some_and(|j| j.picker.id == id && j.delivered),
                "文件选择请求已失效"
            );
            dialogs.pending.take().unwrap()
        };
        if paths.is_empty() {
            return Ok(Response::Applied);
        }
        let grant = access
            .peer_permissions(&job.peer)?
            .context("请求方已断开")?
            .1
            .details();
        ensure!(
            job.expires > Instant::now()
                && grant.manage_server
                && grant.file_transfer
                && access
                    .sessions
                    .center_authority(&job.source, &job.peer, None)?,
            "文件选择请求已失效"
        );
        let selected = access.sessions.push_host_files(&job.target, paths)?;
        Ok(Response::FilesQueued { selected })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_admin::Client;

    #[test]
    fn command_scope_never_accepts_a_path_or_a_generic_manager_request() {
        for message in [
            serde_json::json!({"operation":"pick","session":"fixture","folder":false,"paths":["untrusted"]}),
            serde_json::json!({"operation":"save","settings":{}}),
            serde_json::json!({"operation":"session_push_files","session":"fixture","paths":[]}),
            serde_json::json!({"operation":"input","session":"fixture","device":"administrator","enabled":true}),
        ] {
            assert!(serde_json::from_value::<Command>(message).is_err());
        }
    }

    #[test]
    fn retired_media_cannot_deliver_a_reply_to_another_window_or_request() {
        let client = Client::default();
        let mut worker = client.attach();
        client.available.store(true, Ordering::Release);
        assert!(client.request_center(Command::Inspect).is_err());
        client.center.supported.store(true, Ordering::Release);
        let mut first = client.request_center(Command::Inspect).unwrap();
        let old = worker.try_recv().unwrap();
        assert!(client.request_center(Command::AllViewOnly).is_err());
        let mut worker = client.attach();
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(!client.center.supported());
        client.available.store(true, Ordering::Release);
        client.center.supported.store(true, Ordering::Release);
        let mut next = client.request_center(Command::Inspect).unwrap();
        let current = worker.try_recv().unwrap();
        client.receive(
            old.id,
            Response::Error {
                message: "old".into(),
            },
        );
        assert!(matches!(
            next.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        client.receive(
            current.id,
            Response::Error {
                message: "current".into(),
            },
        );
        assert_eq!(next.try_recv().unwrap().unwrap_err(), "current");
    }
}

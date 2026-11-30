//! Stream-scoped requests for privacy on the physical host. Each media session
//! owns only its own request; the last owner releases the platform guard.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Screen,
    Speaker,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub can_change: bool,
    pub screen_supported: bool,
    pub mute_supported: bool,
    pub screen_owned: bool,
    pub mute_owned: bool,
    pub screen_active: bool,
    pub mute_active: bool,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) enum Operation {
    Inspect,
    Set(Kind, bool),
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Command {
    pub id: u64,
    pub operation: Operation,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Reply {
    pub id: u64,
    pub status: Status,
    pub error: Option<String>,
}

pub struct Snapshot {
    pub status: Option<Status>,
    pub busy: bool,
    pub error: Option<String>,
}
#[derive(Default)]
struct State {
    tx: Option<mpsc::Sender<Command>>,
    status: Option<Status>,
    next: u64,
    pending: Option<(u64, Instant)>,
    last: Option<Instant>,
    error: Option<String>,
}
impl State {
    fn check_deadline(&mut self) {
        if self
            .pending
            .is_some_and(|(_, t)| t.elapsed() >= Duration::from_secs(8))
        {
            self.pending = None;
            self.error = Some("远端未确认隐私设置".into());
        }
    }
    fn request(&mut self, operation: Operation) -> Result<()> {
        self.check_deadline();
        ensure!(self.pending.is_none(), "正在等待远端确认");
        self.next = self.next.wrapping_add(1);
        self.tx
            .as_ref()
            .context("当前连接不支持远端隐私设置")?
            .try_send(Command {
                id: self.next,
                operation,
            })?;
        let now = Instant::now();
        self.pending = Some((self.next, now));
        self.last = Some(now);
        Ok(())
    }
}
#[derive(Default)]
pub struct Client(Mutex<State>);
impl Client {
    pub(crate) fn attach(&self) -> mpsc::Receiver<Command> {
        let (tx, rx) = mpsc::channel(1);
        let mut s = self.0.lock().unwrap();
        *s = State {
            next: s.next,
            tx: Some(tx),
            ..Default::default()
        };
        rx
    }
    pub(crate) fn retire(&self) {
        let mut s = self.0.lock().unwrap();
        *s = State {
            next: s.next,
            ..Default::default()
        };
    }
    pub(crate) fn receive(&self, reply: Reply) {
        let mut s = self.0.lock().unwrap();
        if s.tx.is_none() || (reply.id != 0 && !s.pending.is_some_and(|(id, _)| id == reply.id)) {
            return;
        }
        s.status = Some(reply.status);
        if reply.id != 0 {
            s.pending = None;
        }
        if reply.error.is_some() {
            s.error = reply.error;
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut s = self.0.lock().unwrap();
        s.check_deadline();
        Snapshot {
            status: s.status,
            busy: s.pending.is_some(),
            error: s.error.clone(),
        }
    }
    pub fn refresh(&self) {
        let mut s = self.0.lock().unwrap();
        s.check_deadline();
        if s.status.is_some()
            && s.pending.is_none()
            && s.last.is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            let _ = s.request(Operation::Inspect);
        }
    }
    pub fn set(&self, kind: Kind, enabled: bool) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        let status = s.status.context("主机未提供隐私控制")?;
        ensure!(
            match kind {
                Kind::Screen => status.screen_supported || (!enabled && status.screen_owned),
                Kind::Speaker => status.mute_supported || (!enabled && status.mute_owned),
            },
            "主机不支持此隐私功能"
        );
        ensure!(
            status.can_change || !enabled,
            "当前会话无权修改远端隐私设置"
        );
        s.request(Operation::Set(kind, enabled))?;
        s.error = None;
        Ok(())
    }
}

struct Owners<T> {
    ids: HashSet<String>,
    guard: Option<T>,
}
impl<T> Default for Owners<T> {
    fn default() -> Self {
        Self {
            ids: HashSet::new(),
            guard: None,
        }
    }
}
impl<T> Owners<T> {
    fn release(&mut self, id: &str) {
        self.ids.remove(id);
        if self.ids.is_empty() {
            self.guard = None;
        }
    }
    fn apply(
        &mut self,
        id: &str,
        on: bool,
        start: impl FnOnce() -> Result<T>,
        active: impl FnOnce(&T) -> bool,
    ) -> Result<()> {
        if on {
            if !self.guard.as_ref().is_some_and(active) {
                drop(self.guard.take());
                self.guard = Some(start()?);
            }
            self.ids.insert(id.into());
        } else {
            self.release(id);
        }
        Ok(())
    }
}
use uu_capture::privacy::ScreenBlank;
use uu_media::audio_capture::SpeakerMute;
#[derive(Default)]
struct Guards {
    screen: Owners<ScreenBlank>,
    speaker: Owners<SpeakerMute>,
}
impl Guards {
    fn status(&self, id: &str, can_change: bool) -> Status {
        Status {
            can_change,
            screen_supported: ScreenBlank::supported(),
            mute_supported: SpeakerMute::supported(),
            screen_owned: self.screen.ids.contains(id),
            mute_owned: self.speaker.ids.contains(id),
            screen_active: self.screen.guard.as_ref().is_some_and(ScreenBlank::active),
            mute_active: self.speaker.guard.as_ref().is_some_and(SpeakerMute::active),
        }
    }
}
#[derive(Default)]
pub(crate) struct Host(Mutex<Guards>);
impl Host {
    pub(crate) fn command(
        &self,
        id: &str,
        command: Command,
        permission: impl FnOnce() -> Option<bool>,
    ) -> Option<Reply> {
        let mut state = self.0.lock().unwrap();
        // Look up the live session while holding the same lock that serializes
        // cleanup. A late task cannot recreate a lease after its owner retires.
        let can_change = permission()?;
        let result = match command.operation {
            Operation::Inspect => Ok(()),
            Operation::Set(_, true) if !can_change => {
                Err(anyhow::anyhow!("当前会话无权修改远端隐私设置"))
            }
            Operation::Set(Kind::Screen, on) => {
                state
                    .screen
                    .apply(id, on, ScreenBlank::acquire, ScreenBlank::active)
            }
            Operation::Set(Kind::Speaker, on) => {
                state
                    .speaker
                    .apply(id, on, SpeakerMute::acquire, SpeakerMute::active)
            }
        };
        Some(Reply {
            id: command.id,
            status: state.status(id, can_change),
            error: result
                .err()
                .map(|e: anyhow::Error| e.to_string().chars().take(512).collect()),
        })
    }
    pub(crate) fn release(&self, id: &str) {
        let mut s = self.0.lock().unwrap();
        s.screen.release(id);
        s.speaker.release(id);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn client_waits_for_confirmation_and_discards_old_generation_replies() {
        let client = Client::default();
        let mut commands = client.attach();
        let capable = Status {
            can_change: true,
            screen_supported: true,
            ..Default::default()
        };
        client.receive(Reply {
            id: 0,
            status: capable,
            error: None,
        });
        client.set(Kind::Screen, true).unwrap();
        let first = commands.try_recv().unwrap().id;
        assert!(!client.snapshot().status.unwrap().screen_owned && client.snapshot().busy);
        let mut next = client.attach();
        client.receive(Reply {
            id: 0,
            status: capable,
            error: None,
        });
        client.set(Kind::Screen, true).unwrap();
        let second = next.try_recv().unwrap().id;
        let applied = Status {
            screen_owned: true,
            screen_active: true,
            ..capable
        };
        client.receive(Reply {
            id: first,
            status: applied,
            error: None,
        });
        assert!(client.snapshot().busy);
        client.receive(Reply {
            id: second,
            status: applied,
            error: None,
        });
        assert!(client.snapshot().status.unwrap().screen_active && !client.snapshot().busy);
        client.retire();
        assert!(client.snapshot().status.is_none());
    }
    #[test]
    fn missing_session_or_denied_grant_cannot_acquire_a_host_output() {
        let host = Host::default();
        let set = Command {
            id: 1,
            operation: Operation::Set(Kind::Screen, true),
        };
        assert!(host.command("retired", set, || None).is_none());
        let reply = host.command("viewer", set, || Some(false)).unwrap();
        assert!(reply.error.is_some() && !reply.status.screen_owned);
    }
    #[test]
    fn a_new_explicit_request_can_replace_a_lost_platform_lease() {
        let mut owners = Owners::default();
        let old = std::sync::Arc::new(());
        owners
            .apply("first", true, || Ok(old.clone()), |_| true)
            .unwrap();
        owners
            .apply(
                "second",
                true,
                || {
                    assert_eq!(std::sync::Arc::strong_count(&old), 1);
                    Ok(std::sync::Arc::new(()))
                },
                |_| false,
            )
            .unwrap();
        assert!(owners.ids.contains("first") && owners.ids.contains("second"));
    }
    #[test]
    fn last_owner_releases_and_failed_start_records_no_claim() {
        let mut owners = Owners::default();
        assert!(owners
            .apply("a", true, || anyhow::bail!("unavailable"), |_: &bool| true)
            .is_err());
        assert!(owners.ids.is_empty());
        owners.apply("a", true, || Ok(true), |v| *v).unwrap();
        owners
            .apply("b", true, || panic!("duplicate physical operation"), |v| *v)
            .unwrap();
        owners.release("a");
        assert_eq!(owners.guard, Some(true));
        owners.release("b");
        assert!(owners.guard.is_none());
    }
}

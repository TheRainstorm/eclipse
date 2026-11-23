//! Control of the Windows HDR setting on the display captured by this session.
use serde::{Deserialize, Serialize};
use std::{sync::Mutex, time::{Duration, Instant}};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Color {
    pub supported: bool,
    pub enabled: bool,
    pub active: bool,
    pub writable: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    Inspect,
    Set { enabled: bool },
    Toggle,
}

impl Operation {
    #[cfg(windows)]
    pub(crate) fn target(self, enabled: bool) -> Option<bool> {
        match self {
            Self::Inspect => None,
            Self::Set { enabled } => Some(enabled),
            Self::Toggle => Some(!enabled),
        }
    }

    fn writes(self) -> bool { !matches!(self, Self::Inspect) }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Command {
    pub id: u64,
    pub operation: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reply {
    pub id: u64,
    pub result: Result<Color, String>,
}

#[derive(Default)]
pub struct Client(Mutex<State>);

#[derive(Default)]
struct State {
    sender: Option<mpsc::Sender<Command>>,
    available: bool,
    color: Option<Color>,
    query_error: Option<String>,
    result: Option<Result<Color, String>>,
    pending: Option<(Command, Instant)>,
    last_query: Option<Instant>,
    next: u64,
}

pub struct Snapshot {
    pub available: bool,
    pub color: Option<Color>,
    pub query_error: Option<String>,
    pub busy: bool,
}

impl Client {
    pub(crate) fn attach(&self) -> mpsc::Receiver<Command> {
        let (sender, receiver) = mpsc::channel(1);
        let mut state = self.0.lock().unwrap();
        state.retire();
        state.sender = Some(sender);
        receiver
    }

    pub(crate) fn retire(&self) { self.0.lock().unwrap().retire(); }

    pub(crate) fn advertise(&self) { self.0.lock().unwrap().available = true; }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.0.lock().unwrap();
        Snapshot { available: state.available, color: state.color, query_error: state.query_error.clone(), busy: state.pending.is_some() }
    }

    /// Called by the menu only. Session startup never waits for a CCD query.
    pub fn refresh(&self) {
        let mut state = self.0.lock().unwrap();
        if state.available && state.pending.is_none()
            && state.last_query.is_none_or(|at| at.elapsed() >= Duration::from_secs(2))
        {
            let _ = state.submit(Operation::Inspect);
        }
    }

    pub fn change(&self, enabled: Option<bool>) -> Result<(), &'static str> {
        let operation = enabled.map_or(Operation::Toggle, |enabled| Operation::Set { enabled });
        self.0.lock().unwrap().submit(operation)
    }

    pub(crate) fn receive(&self, reply: Reply) {
        self.0.lock().unwrap().receive(reply);
    }

    pub fn take_result(&self) -> Option<Result<Color, String>> {
        let mut state = self.0.try_lock().ok()?;
        if let Some((command, at)) = state.pending {
            if at.elapsed() >= Duration::from_secs(8) {
                state.receive(Reply { id: command.id, result: Err(unknown()) });
            }
        }
        state.result.take()
    }
}

fn unknown() -> String { uu_i18n::text("远端 HDR 状态尚未确认").into() }

impl State {
    fn submit(&mut self, operation: Operation) -> Result<(), &'static str> {
        let sender = self.sender.as_ref().filter(|_| self.available)
            .ok_or_else(|| uu_i18n::text("当前连接未提供远端 HDR 控制"))?;
        if self.pending.is_some() {
            return Err(uu_i18n::text("正在等待远端 HDR 确认"));
        }
        self.next = self.next.wrapping_add(1);
        let command = Command { id: self.next, operation };
        sender.try_send(command).map_err(|_| uu_i18n::text("当前连接未提供远端 HDR 控制"))?;
        let now = Instant::now();
        self.pending = Some((command, now));
        self.last_query = Some(now);
        Ok(())
    }

    fn receive(&mut self, reply: Reply) {
        let Some((request, _)) = self.pending.filter(|(command, _)| command.id == reply.id) else { return; };
        self.pending = None;
        self.last_query = Some(Instant::now());
        if let Ok(color) = reply.result {
            self.color = Some(color);
            self.query_error = None;
        }
        if request.operation.writes() {
            self.result = Some(reply.result);
        } else {
            self.query_error = reply.result.err();
        }
    }

    fn retire(&mut self) {
        if self.pending.take().is_some_and(|(command, _)| command.operation.writes()) {
            self.result = Some(Err(unknown()));
        }
        self.available = false;
        self.color = None;
        self.query_error = None;
        self.last_query = None;
        self.sender = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_media_generation_cannot_apply_an_old_reply() {
        let client = Client::default();
        let mut first = client.attach();
        assert!(client.change(None).is_err());
        client.advertise();
        client.change(None).unwrap();
        let old = first.try_recv().unwrap();
        let mut second = client.attach();
        client.advertise();
        assert!(client.take_result().unwrap().is_err());
        client.refresh();
        let current = second.try_recv().unwrap();
        let color = Color { supported: true, enabled: true, active: true, writable: true };
        client.receive(Reply { id: old.id, result: Ok(color) });
        assert!(client.snapshot().busy);
        assert!(client.snapshot().color.is_none());
        client.receive(Reply { id: current.id, result: Ok(color) });
        assert_eq!(client.snapshot().color, Some(color));
        assert!(client.take_result().is_none());
    }
}

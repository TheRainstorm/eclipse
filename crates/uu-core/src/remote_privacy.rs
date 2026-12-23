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
    Input,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub blank_screen: bool,
    pub mute_speakers: bool,
    pub block_local_input: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            blank_screen: false,
            mute_speakers: true,
            block_local_input: false,
        }
    }
}
impl Preferences {
    pub fn set(&mut self, kind: Kind, enabled: bool) {
        match kind {
            Kind::Screen => self.blank_screen = enabled,
            Kind::Speaker => self.mute_speakers = enabled,
            Kind::Input => self.block_local_input = enabled,
        }
    }
    fn enabled(self, kind: Kind) -> bool {
        match kind {
            Kind::Screen => self.blank_screen,
            Kind::Speaker => self.mute_speakers,
            Kind::Input => self.block_local_input,
        }
    }
    fn requests(self) -> [(Kind, bool); 3] {
        [
            (Kind::Screen, self.blank_screen),
            (Kind::Speaker, self.mute_speakers),
            (Kind::Input, self.block_local_input),
        ]
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Status {
    pub can_change: bool,
    pub screen_supported: bool,
    pub mute_supported: bool,
    /// Older hosts can mute the endpoint but do not guarantee audible capture.
    #[serde(default)]
    pub mute_preserves_stream: bool,
    pub screen_owned: bool,
    pub mute_owned: bool,
    pub screen_active: bool,
    pub mute_active: bool,
    /// Changes when a local user dismisses the curtain, independent of mute.
    #[serde(default)]
    pub screen_epoch: u64,
    #[serde(default)]
    pub screen_dismissed: bool,
    #[serde(default)]
    pub input_supported: bool,
    #[serde(default)]
    pub input_owned: bool,
    #[serde(default)]
    pub input_active: bool,
    #[serde(default)]
    pub input_epoch: u64,
    #[serde(default)]
    pub input_dismissed: bool,
}
impl Status {
    pub fn owned(self, kind: Kind) -> bool {
        match kind {
            Kind::Screen => self.screen_owned,
            Kind::Speaker => self.mute_owned,
            Kind::Input => self.input_owned,
        }
    }
    pub fn supported(self, kind: Kind) -> bool {
        match kind {
            Kind::Screen => self.screen_supported,
            Kind::Speaker => self.mute_supported && self.mute_preserves_stream,
            Kind::Input => self.input_supported,
        }
    }
    pub fn permits(self, kind: Kind, enabled: bool) -> bool {
        (self.supported(kind) && self.can_change) || (!enabled && self.owned(kind))
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_epoch: Option<u64>,
}
impl Command {
    pub(crate) const ANNOUNCE: Self = Self {
        id: 0,
        operation: Operation::Inspect,
        screen_epoch: None,
        input_epoch: None,
    };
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
    // CLI probes and other observers never opt into profile side effects.
    preferences: Option<Preferences>,
    queued: std::collections::VecDeque<(Kind, bool)>,
    media_ready: bool,
    suppress_screen_default: bool,
    suppress_input_default: bool,
    check_initial_permission: bool,
    status: Option<Status>,
    next: u64,
    pending: Option<(u64, Instant)>,
    last: Option<Instant>,
    error: Option<String>,
}
impl State {
    fn apply_preferences(&mut self) {
        let Some(status) = self.status else { return };
        if !self.media_ready || self.pending.is_some() {
            return;
        }
        // The unsolicited capability announcement can precede host admission.
        // Inspect once after the first image; a confirmed denial never sends a set.
        if self.check_initial_permission {
            self.check_initial_permission = false;
            if !status.can_change
                && self
                    .queued
                    .iter()
                    .any(|(kind, on)| *on && status.supported(*kind))
            {
                if let Err(error) = self.request(Operation::Inspect) {
                    self.error = Some(error.to_string());
                }
                return;
            }
        }
        while self.pending.is_none() {
            let Some((kind, enabled)) = self.queued.pop_front() else {
                break;
            };
            if kind == Kind::Screen && enabled && self.suppress_screen_default {
                continue;
            }
            if kind == Kind::Input && enabled && self.suppress_input_default {
                continue;
            }
            if enabled != status.owned(kind) && status.permits(kind, enabled) {
                if let Err(error) = self.request(Operation::Set(kind, enabled)) {
                    self.error = Some(error.to_string());
                }
            }
        }
    }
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
                screen_epoch: self
                    .status
                    .filter(|_| matches!(operation, Operation::Set(Kind::Screen, true)))
                    .map(|s| s.screen_epoch),
                input_epoch: self
                    .status
                    .filter(|_| matches!(operation, Operation::Set(Kind::Input, true)))
                    .map(|s| s.input_epoch),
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
            preferences: s.preferences,
            media_ready: s.media_ready,
            suppress_screen_default: s.suppress_screen_default,
            suppress_input_default: s.suppress_input_default,
            check_initial_permission: s.media_ready,
            queued: s
                .preferences
                .into_iter()
                .flat_map(Preferences::requests)
                .collect(),
            tx: Some(tx),
            ..Default::default()
        };
        rx
    }
    pub(crate) fn retire(&self) {
        let mut s = self.0.lock().unwrap();
        *s = State {
            next: s.next,
            preferences: s.preferences,
            suppress_screen_default: s.suppress_screen_default,
            suppress_input_default: s.suppress_input_default,
            ..Default::default()
        };
    }
    pub(crate) fn receive(&self, reply: Reply) {
        let mut s = self.0.lock().unwrap();
        if s.tx.is_none() || (reply.id != 0 && !s.pending.is_some_and(|(id, _)| id == reply.id)) {
            return;
        }
        let mut status = reply.status;
        // A status push can overtake a request that was acknowledged just
        // before the physical keypress. Retire that request, keep the newer curtain.
        if let Some(newer) = s
            .status
            .filter(|current| current.screen_epoch > status.screen_epoch)
        {
            status.screen_epoch = newer.screen_epoch;
            status.screen_dismissed = newer.screen_dismissed;
            status.screen_owned = newer.screen_owned;
            status.screen_active = newer.screen_active;
        }
        if let Some(newer) = s
            .status
            .filter(|current| current.input_epoch > status.input_epoch)
        {
            status.input_epoch = newer.input_epoch;
            status.input_dismissed = newer.input_dismissed;
            status.input_owned = newer.input_owned;
            status.input_active = newer.input_active;
        }
        // Transport reconnection may allocate a new host session id. The same
        // open viewer still honors the host user's dismissal across that change.
        if status.screen_dismissed {
            s.suppress_screen_default = true;
        } else if status.screen_owned && status.screen_active {
            s.suppress_screen_default = false;
        }
        if status.input_dismissed {
            s.suppress_input_default = true;
        } else if status.input_owned && status.input_active {
            s.suppress_input_default = false;
        }
        s.status = Some(status);
        if reply.id != 0 {
            s.pending = None;
        }
        if reply.error.is_some() {
            s.error = reply.error;
        }
        s.apply_preferences();
    }
    /// Apply each changed preference once, after receiving this host's capabilities.
    /// A manual change or a failed host reply is never followed by an automatic retry.
    pub fn configure(&self, preferences: Preferences) {
        let mut s = self.0.lock().unwrap();
        let previous = s.preferences.replace(preferences);
        for (kind, enabled) in preferences.requests() {
            if previous.is_none_or(|old| old.enabled(kind) != enabled) {
                s.queued.retain(|(queued, _)| *queued != kind);
                s.queued.push_back((kind, enabled));
            }
        }
        s.apply_preferences();
    }
    /// The GUI calls this for a first image, independently of the active menu or display.
    pub fn media_ready(&self) {
        let mut s = self.0.lock().unwrap();
        if !s.media_ready {
            s.media_ready = true;
            s.check_initial_permission = true;
            s.apply_preferences();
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
            status.supported(kind) || (!enabled && status.owned(kind)),
            "主机不支持此隐私功能"
        );
        ensure!(
            status.permits(kind, enabled),
            "当前会话无权修改远端隐私设置"
        );
        s.request(Operation::Set(kind, enabled))?;
        if kind == Kind::Screen {
            s.suppress_screen_default = false;
        } else if kind == Kind::Input {
            s.suppress_input_default = false;
        }
        s.queued.retain(|(queued, _)| *queued != kind);
        if let Some(preferences) = s.preferences.as_mut() {
            preferences.set(kind, enabled);
        }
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
use uu_input::local_activity::LocalInputBlock;
use uu_media::audio_capture::SpeakerMute;
#[derive(Default)]
struct Guards {
    screen: Owners<ScreenBlank>,
    speaker: Owners<SpeakerMute>,
    input: Owners<LocalInputBlock>,
    local: Dismissals,
    local_input: Dismissals,
}
#[derive(Default)]
struct Dismissals {
    epoch: u64,
    sessions: HashSet<String>,
}
impl Dismissals {
    fn reconcile<T>(&mut self, screen: &mut Owners<T>, dismissed: impl FnOnce(&T) -> bool) {
        if screen.guard.as_ref().is_some_and(dismissed) {
            self.sessions.extend(screen.ids.drain());
            self.epoch = self.epoch.saturating_add(1);
            screen.guard.take();
        }
    }
    fn accepts(&self, session: &str, observed: Option<u64>) -> bool {
        observed.map_or_else(
            || !self.sessions.contains(session),
            |epoch| epoch == self.epoch,
        )
    }
}
impl Guards {
    fn reconcile(&mut self) {
        self.local
            .reconcile(&mut self.screen, ScreenBlank::dismissed_locally);
        self.local_input
            .reconcile(&mut self.input, LocalInputBlock::dismissed_locally);
    }
    fn status(&self, id: &str, can_change: bool) -> Status {
        let mute_supported = SpeakerMute::supported();
        Status {
            can_change,
            screen_supported: ScreenBlank::supported(),
            mute_supported,
            mute_preserves_stream: mute_supported,
            screen_owned: self.screen.ids.contains(id),
            mute_owned: self.speaker.ids.contains(id),
            screen_active: self.screen.guard.as_ref().is_some_and(ScreenBlank::active),
            mute_active: self.speaker.guard.as_ref().is_some_and(SpeakerMute::active),
            screen_epoch: self.local.epoch,
            screen_dismissed: self.local.sessions.contains(id),
            input_supported: LocalInputBlock::supported(),
            input_owned: self.input.ids.contains(id),
            input_active: self.input.guard.as_ref().is_some_and(LocalInputBlock::active),
            input_epoch: self.local_input.epoch,
            input_dismissed: self.local_input.sessions.contains(id),
        }
    }
}
#[derive(Default)]
pub(crate) struct Host(Mutex<Guards>);
impl Host {
    /// The heartbeat only schedules a worker when a viewer has missed a local
    /// dismissal. Avoid probing DWM or permissions on every input-channel ping.
    pub(crate) fn dismissal_changed(&self, announced_screen: u64, announced_input: u64) -> bool {
        self.0.try_lock().is_ok_and(|s| {
            s.local.epoch != announced_screen
                || s.local_input.epoch != announced_input
                || s.screen
                    .guard
                    .as_ref()
                    .is_some_and(ScreenBlank::dismissed_locally)
                || s.input
                    .guard
                    .as_ref()
                    .is_some_and(LocalInputBlock::dismissed_locally)
        })
    }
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
        state.reconcile();
        let result = match command.operation {
            Operation::Inspect => Ok(()),
            Operation::Set(_, true) if !can_change => {
                Err(anyhow::anyhow!("当前会话无权修改远端隐私设置"))
            }
            Operation::Set(Kind::Screen, true)
                if !state.local.accepts(id, command.screen_epoch) =>
            {
                Ok(())
            }
            Operation::Set(Kind::Screen, on) => {
                // A keypress racing this check cancels this very request in
                // reconcile below. Never replace a freshly dismissed guard.
                let result = state.screen.apply(id, on, ScreenBlank::acquire, |guard| {
                    guard.active() || guard.dismissed_locally()
                });
                if result.is_ok() {
                    state.local.sessions.remove(id);
                }
                result
            }
            Operation::Set(Kind::Speaker, on) => {
                state
                    .speaker
                    .apply(id, on, SpeakerMute::acquire, SpeakerMute::active)
            }
            Operation::Set(Kind::Input, true)
                if !state.local_input.accepts(id, command.input_epoch) =>
            {
                Ok(())
            }
            Operation::Set(Kind::Input, on) => {
                let result = state.input.apply(
                    id,
                    on,
                    || LocalInputBlock::acquire().map_err(anyhow::Error::from),
                    |guard| guard.active() || guard.dismissed_locally(),
                );
                if result.is_ok() {
                    state.local_input.sessions.remove(id);
                }
                result
            }
        };
        state.reconcile();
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
        s.reconcile();
        s.local.sessions.remove(id);
        s.local_input.sessions.remove(id);
        s.screen.release(id);
        s.speaker.release(id);
        s.input.release(id);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_dismissal_clears_all_current_screen_owners_and_rejects_stale_enable() {
        let mut screen = Owners {
            ids: HashSet::from(["first".into(), "second".into()]),
            guard: Some(true),
        };
        let mut local = Dismissals::default();
        local.reconcile(&mut screen, |pressed| *pressed);
        assert!(screen.ids.is_empty() && screen.guard.is_none());
        assert_eq!(local.epoch, 1);
        for id in ["first", "second"] {
            assert!(!local.accepts(id, None));
            assert!(!local.accepts(id, Some(0)));
            assert!(local.accepts(id, Some(local.epoch)));
        }
        assert!(!local.accepts("pending-first-request", Some(0)));
        local.reconcile(&mut screen, |_| true);
        assert_eq!(local.epoch, 1);
    }
    #[test]
    fn dismissal_survives_late_ack_and_media_renewal_until_explicit_enable() {
        let client = Client::default();
        let mut tx = client.attach();
        client.configure(Preferences {
            blank_screen: true,
            mute_speakers: true,
            block_local_input: false,
        });
        client.media_ready();
        let capable = Status {
            can_change: true,
            screen_supported: true,
            mute_owned: true,
            mute_active: true,
            mute_supported: true,
            mute_preserves_stream: true,
            ..Default::default()
        };
        let announce = |id, status| {
            client.receive(Reply {
                id,
                status,
                error: None,
            })
        };
        announce(0, capable);
        let enable = tx.try_recv().unwrap();
        assert_eq!(enable.screen_epoch, Some(0));
        let dismissed = Status {
            screen_epoch: 1,
            screen_dismissed: true,
            ..capable
        };
        announce(0, dismissed);
        announce(
            enable.id,
            Status {
                screen_owned: true,
                screen_active: true,
                ..capable
            },
        );
        let actual = client.snapshot().status.unwrap();
        assert!(
            !actual.screen_owned
                && !actual.screen_active
                && actual.mute_owned
                && actual.mute_active
        );
        assert!(tx.try_recv().is_err() && !client.snapshot().busy);
        client.retire();
        let mut renewed = client.attach();
        client.media_ready();
        announce(
            0,
            Status {
                screen_dismissed: false,
                ..dismissed
            },
        );
        assert!(renewed.try_recv().is_err());
        client.set(Kind::Screen, true).unwrap();
        let explicit = renewed.try_recv().unwrap();
        assert_eq!(explicit.screen_epoch, Some(1));
        announce(
            explicit.id,
            Status {
                screen_epoch: 1,
                screen_owned: true,
                screen_active: true,
                ..capable
            },
        );
        assert!(client.snapshot().status.unwrap().screen_owned);
    }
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
    fn profile_requires_media_and_permission_then_respects_live_choice_and_new_sessions() {
        let client = Client::default();
        let mut commands = client.attach();
        let preferences = Preferences {
            blank_screen: true,
            mute_speakers: true,
            block_local_input: false,
        };
        client.configure(preferences);
        let early = Status {
            screen_supported: true,
            mute_supported: true,
            mute_preserves_stream: true,
            ..Default::default()
        };
        let announce = |client: &Client, id, status| {
            client.receive(Reply {
                id,
                status,
                error: None,
            })
        };
        announce(&client, 0, early);
        assert!(commands.try_recv().is_err());
        client.media_ready();
        let inspect = commands.try_recv().unwrap();
        assert!(matches!(inspect.operation, Operation::Inspect));
        let active = Status {
            can_change: true,
            ..early
        };
        announce(&client, inspect.id, active);
        let blank = commands.try_recv().unwrap();
        assert!(matches!(
            blank.operation,
            Operation::Set(Kind::Screen, true)
        ));
        // Wait for the screen acknowledgement before requesting the speaker lease.
        assert!(commands.try_recv().is_err());
        let screen = Status {
            screen_owned: true,
            screen_active: true,
            ..active
        };
        announce(&client, blank.id, screen);
        let mute = commands.try_recv().unwrap();
        assert!(matches!(
            mute.operation,
            Operation::Set(Kind::Speaker, true)
        ));
        let both = Status {
            mute_owned: true,
            mute_active: true,
            ..screen
        };
        announce(&client, mute.id, both);
        client.set(Kind::Speaker, false).unwrap();
        let unmute = commands.try_recv().unwrap();
        announce(&client, unmute.id, screen);
        client.media_ready(); // selecting another track must not reapply either default
        announce(&client, 0, screen);
        assert!(commands.try_recv().is_err());

        client.retire();
        let mut reconnected = client.attach();
        client.media_ready();
        announce(&client, 0, active);
        let blank = reconnected.try_recv().unwrap();
        assert!(matches!(
            blank.operation,
            Operation::Set(Kind::Screen, true)
        ));
        announce(&client, blank.id, screen);
        assert!(
            reconnected.try_recv().is_err(),
            "the live mute override survives transport reconnection"
        );
        let next = Client::default();
        let mut fresh = next.attach();
        next.configure(Preferences::default());
        next.media_ready();
        announce(&next, 0, active);
        assert!(matches!(
            fresh.try_recv().unwrap().operation,
            Operation::Set(Kind::Speaker, true)
        ));
    }
    #[test]
    fn profile_never_changes_unsupported_or_denied_outputs_or_retries_a_failure() {
        for (can_change, supported) in [(true, false), (false, true), (true, true)] {
            let client = Client::default();
            let mut commands = client.attach();
            client.configure(Preferences::default());
            client.media_ready();
            let status = Status {
                can_change,
                mute_supported: supported,
                mute_preserves_stream: supported,
                ..Default::default()
            };
            client.receive(Reply {
                id: 0,
                status,
                error: None,
            });
            if !can_change {
                let check = commands.try_recv().unwrap();
                assert!(matches!(check.operation, Operation::Inspect));
                client.receive(Reply {
                    id: check.id,
                    status,
                    error: None,
                });
            } else if supported {
                let request = commands.try_recv().unwrap();
                assert!(matches!(
                    request.operation,
                    Operation::Set(Kind::Speaker, true)
                ));
                client.receive(Reply {
                    id: request.id,
                    status,
                    error: Some("audio routing unavailable".into()),
                });
                assert!(client.snapshot().error.is_some());
            }
            client.configure(Preferences::default());
            client.media_ready();
            assert!(commands.try_recv().is_err());
            assert!(!client.snapshot().status.unwrap().mute_owned);
        }
    }

    #[test]
    fn older_speaker_capability_cannot_silence_a_stream() {
        let status: Status = serde_json::from_value(serde_json::json!({
            "can_change":true, "screen_supported":true, "mute_supported":true,
            "screen_owned":false, "mute_owned":false, "screen_active":false, "mute_active":false
        }))
        .unwrap();
        let client = Client::default();
        let mut commands = client.attach();
        client.configure(Preferences::default());
        client.media_ready();
        client.receive(Reply {
            id: 0,
            status,
            error: None,
        });
        assert!(commands.try_recv().is_err());
        assert!(client.set(Kind::Speaker, true).is_err());
        // A preexisting lease can always be released after a downgrade.
        client.receive(Reply {
            id: 0,
            status: Status {
                mute_owned: true,
                ..status
            },
            error: None,
        });
        client.set(Kind::Speaker, false).unwrap();
        assert!(matches!(
            commands.try_recv().unwrap().operation,
            Operation::Set(Kind::Speaker, false)
        ));
    }

    #[test]
    fn missing_session_or_denied_grant_cannot_acquire_a_host_output() {
        let host = Host::default();
        let set = Command {
            id: 1,
            operation: Operation::Set(Kind::Screen, true),
            screen_epoch: None,
            input_epoch: None,
        };
        assert!(host.command("retired", set, || None).is_none());
        let reply = host.command("viewer", set, || Some(false)).unwrap();
        assert!(reply.error.is_some() && !reply.status.screen_owned);
    }
    #[test]
    fn legacy_status_without_input_fields_deserializes_cleanly_and_blocks_input_toggle() {
        let legacy_json = r#"{
            "can_change": true,
            "screen_supported": true,
            "screen_owned": false,
            "screen_active": false,
            "screen_epoch": 0,
            "screen_dismissed": false,
            "mute_supported": true,
            "mute_preserves_stream": true,
            "mute_owned": false,
            "mute_active": false
        }"#;
        let status: Status = serde_json::from_str(legacy_json).unwrap();
        assert!(status.screen_supported);
        assert!(!status.input_supported);
        assert!(!status.input_owned);
        assert!(!status.input_active);
        assert_eq!(status.input_epoch, 0);
        assert!(!status.input_dismissed);
        assert!(!status.permits(Kind::Input, true));
        assert!(!status.permits(Kind::Input, false));
    }
    #[test]
    fn input_block_permission_and_dismissal_suppress_profile_reapply() {
        let client = Client::default();
        let mut commands = client.attach();
        client.configure(Preferences {
            blank_screen: false,
            mute_speakers: false,
            block_local_input: true,
        });
        let early = Status {
            input_supported: true,
            ..Default::default()
        };
        client.receive(Reply {
            id: 0,
            status: early,
            error: None,
        });
        client.media_ready();
        let inspect = commands.try_recv().unwrap();
        let capable = Status {
            can_change: true,
            ..early
        };
        client.receive(Reply {
            id: inspect.id,
            status: capable,
            error: None,
        });
        let enable = commands.try_recv().unwrap();
        assert!(matches!(enable.operation, Operation::Set(Kind::Input, true)));
        let active = Status {
            input_owned: true,
            input_active: true,
            input_epoch: 1,
            ..capable
        };
        client.receive(Reply {
            id: enable.id,
            status: active,
            error: None,
        });
        // Host local Ctrl+Alt+Esc dismissal increments input_epoch and suppresses reapply.
        client.receive(Reply {
            id: 0,
            status: Status {
                input_owned: false,
                input_active: false,
                input_epoch: 2,
                input_dismissed: true,
                ..capable
            },
            error: None,
        });
        assert!(commands.try_recv().is_err());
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

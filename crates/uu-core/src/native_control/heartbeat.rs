//! A data channel can stay Open while its ordered replies have stopped.
//! RTT uses only the latest ping. Liveness also accepts a delayed, advancing echo.
use crate::{media::ControlHealth, network_probe::NetworkProbe};
use std::time::{Duration, Instant};

const MISSED: u64 = 8;
const REARM_REPLIES: u64 = 30;

#[derive(Default)]
pub(super) struct Heartbeat {
    pub rtt: NetworkProbe,
    pub sent: u64,
    pub received: u64,
    replies: u64,
    outstanding: Option<(u64, Instant)>,
}

impl Heartbeat {
    pub fn begin(&mut self, now: Instant) -> u64 {
        self.sent += 1;
        self.outstanding.get_or_insert((self.sent, now));
        self.rtt.begin(self.sent);
        self.sent
    }

    pub fn reply(&mut self, sequence: u64) -> Option<(u32, u32)> {
        if sequence <= self.received || sequence > self.sent {
            return None;
        }
        self.received = sequence;
        self.replies += 1;
        self.outstanding = None;
        self.rtt.reply_sequence(sequence)
    }

    pub fn health(&self, now: Instant, negotiated: bool, already_renewed: bool) -> ControlHealth {
        let Some((first, since)) = self.outstanding else {
            return ControlHealth::Normal;
        };
        // Require both real attempts and elapsed time. A laptop resume or a
        // delayed event loop must not consume the entire timeout in one tick.
        if self.received == 0
            || self.sent - first + 1 < MISSED
            || now.saturating_duration_since(since) < Duration::from_secs(MISSED)
        {
            return ControlHealth::Normal;
        }
        if negotiated && (!already_renewed || self.replies >= REARM_REPLIES) {
            ControlHealth::Renewing
        } else {
            ControlHealth::Stalled
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ControlHealth::*;

    #[test]
    fn delayed_echo_is_progress_but_duplicates_and_future_echoes_are_not() {
        let mut heart = Heartbeat::default();
        let start = Instant::now();
        for second in 0..50 {
            let now = start + Duration::from_secs(second);
            let sequence = heart.begin(now);
            if sequence > 2 {
                assert!(heart.reply(sequence - 2).is_none());
            }
            assert_eq!(heart.health(now, true, false), Normal);
        }
        let now = start + Duration::from_secs(50);
        for second in 0..MISSED {
            let tick = now + Duration::from_secs(second);
            heart.begin(tick);
            assert!(heart.reply(48).is_none());
            assert!(heart.reply(heart.sent + 1).is_none());
            assert_eq!(heart.health(tick, true, false), Normal);
        }
        let deadline = now + Duration::from_secs(MISSED);
        assert_eq!(heart.health(deadline, true, true), Renewing);
        assert_eq!(heart.health(deadline, false, false), Stalled);
        assert!(heart.reply(heart.sent).is_some());
        assert_eq!(heart.health(deadline, true, true), Normal);
    }

    #[test]
    fn startup_sleep_and_a_flapping_replacement_do_not_loop() {
        let mut heart = Heartbeat::default();
        let start = Instant::now();
        for i in 0..12 {
            heart.begin(start + Duration::from_secs(i));
        }
        let now = start + Duration::from_secs(60);
        assert_eq!(heart.health(now, true, false), Normal);
        heart.reply(heart.sent);
        heart.begin(now);
        let resumed = now + Duration::from_secs(3600);
        assert_eq!(heart.health(resumed, true, false), Normal);
        for i in 1..MISSED {
            heart.begin(resumed + Duration::from_secs(i));
        }
        let deadline = resumed + Duration::from_secs(MISSED);
        assert_eq!(heart.health(deadline, true, false), Renewing);
        assert_eq!(heart.health(deadline, true, true), Stalled);
    }
}

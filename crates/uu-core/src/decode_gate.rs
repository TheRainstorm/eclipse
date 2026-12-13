//! Reference recovery without destroying a healthy decoder on transport loss.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct DecodeGate {
    epoch: Option<u64>,
    first_blocked: Option<(u64, Instant)>,
    pub waiting: bool,
}
impl DecodeGate {
    pub fn accepts(&mut self, sample: u64, latest: u64, idr: bool) -> bool {
        if self.epoch != Some(latest) {
            self.epoch = Some(latest);
            self.first_blocked = None;
            self.waiting = true;
        }
        // A complete queued IDR remains independently decodable even when
        // later pictures have suffered loss. Show it, but keep waiting for a
        // refresh that also covers that later loss before accepting P frames.
        idr || (sample == latest && !self.waiting)
    }
    /// Only complete dependent frames rejected by the current gate count.
    /// Use their arrival span so a burst already queued on the worker cannot
    /// look like a full repair window of usable traffic.
    /// Return true only when feedback needs waking for a new hint.
    pub fn note_blocked_delta(
        &mut self,
        signal: &RecoverySignal,
        request: u64,
        queued_at: Instant,
        window: Duration,
    ) -> bool {
        if !self.waiting || signal.requested() != request {
            return false;
        }
        if let Some((first_request, since)) = self.first_blocked {
            if first_request == request {
                if queued_at.saturating_duration_since(since) < window {
                    return false;
                }
                return signal.resumed.swap(request, Ordering::Release) != request;
            }
        }
        self.first_blocked = Some((request, queued_at));
        false
    }

    pub fn decoded(&mut self, sample: u64, latest: u64, idr: bool) {
        if idr {
            self.waiting = sample != latest;
        }
    }
    pub fn failed(&mut self) {
        self.waiting = true;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn later_loss_does_not_starve_a_complete_queued_idr_or_admit_broken_references() {
        let mut gate = DecodeGate::default();
        assert!(!gate.accepts(0, 0, false));
        assert!(gate.accepts(0, 0, true));
        gate.decoded(0, 0, true);
        assert!(gate.accepts(0, 0, false));
        assert!(gate.accepts(0, 2, true));
        gate.decoded(0, 2, true);
        assert!(!gate.accepts(2, 2, false));
        assert!(!gate.accepts(0, 2, false));
        assert!(gate.accepts(2, 2, true));
        gate.decoded(2, 2, true);
        assert!(gate.accepts(2, 2, false));
        gate.failed();
        assert!(!gate.accepts(2, 2, false));
    }
}

/// A late decode completion cannot clear a newer recovery request.
pub(crate) struct RecoverySignal {
    requested: AtomicU64,
    completed: AtomicU64,
    resumed: AtomicU64,
}
impl Default for RecoverySignal {
    fn default() -> Self {
        Self {
            requested: AtomicU64::new(0),
            completed: AtomicU64::new(u64::MAX),
            resumed: AtomicU64::new(u64::MAX),
        }
    }
}
impl RecoverySignal {
    pub fn requested(&self) -> u64 {
        self.requested.load(Ordering::Acquire)
    }
    pub fn request(&self) {
        self.requested.fetch_add(1, Ordering::AcqRel);
    }
    pub fn complete(&self, request: u64) {
        self.completed.store(request, Ordering::Release);
    }
    pub fn is_waiting(&self) -> bool {
        self.requested() != self.completed.load(Ordering::Acquire)
    }
}
/// Coalesce damage notifications per track, independently of REMB. A new
/// loss after the last PLI can invalidate that response. Once intact traffic
/// resumes, allow one earlier retry for this generation, never a PLI per AU.
#[derive(Default)]
pub(crate) struct RefreshSchedule {
    last: Option<(Instant, u64)>,
    attempts: u32,
}
impl RefreshSchedule {
    pub fn poll(&mut self, signal: &RecoverySignal, now: Instant) -> Option<u32> {
        let request = signal.requested();
        if request == signal.completed.load(Ordering::Acquire) {
            *self = Self::default();
            return None;
        }
        if let Some((sent, previous)) = self.last {
            let resumed = previous != request && signal.resumed.load(Ordering::Acquire) == request;
            let delay = if self.attempts < 2 || resumed {
                200
            } else {
                500
            };
            if now.saturating_duration_since(sent) < Duration::from_millis(delay) {
                return None;
            }
        }
        self.last = Some((now, request));
        self.attempts = self.attempts.saturating_add(1);
        Some(self.attempts)
    }
}

#[cfg(test)]
mod signal_tests {
    use super::*;
    #[test]
    fn uninterrupted_loss_preserves_backoff_and_success_stops_requests() {
        let mut schedule = RefreshSchedule::default();
        let signal = RecoverySignal::default();
        let base = Instant::now();
        let poll = |s: &mut RefreshSchedule, ms| s.poll(&signal, base + Duration::from_millis(ms));
        assert_eq!(poll(&mut schedule, 0), Some(1));
        assert_eq!(poll(&mut schedule, 199), None);
        assert_eq!(poll(&mut schedule, 200), Some(2));
        for ms in 201..700 {
            signal.request();
            assert_eq!(poll(&mut schedule, ms), None);
        }
        assert_eq!(poll(&mut schedule, 700), Some(3));
        assert_eq!(poll(&mut schedule, 1199), None);
        assert_eq!(poll(&mut schedule, 1200), Some(4));
        signal.complete(signal.requested());
        assert_eq!(poll(&mut schedule, 1201), None);
        signal.request();
        assert_eq!(poll(&mut schedule, 1202), Some(1));
    }

    #[test]
    fn resumed_delta_delivery_advances_only_one_retry_and_never_admits_corrupt_references() {
        let mut gate = DecodeGate::default();
        let mut schedule = RefreshSchedule::default();
        let signal = RecoverySignal::default();
        let base = Instant::now();
        let at = |ms| base + Duration::from_millis(ms);
        let repair = Duration::from_millis(60);
        assert_eq!(schedule.poll(&signal, at(0)), Some(1));
        assert_eq!(schedule.poll(&signal, at(200)), Some(2));
        signal.request();
        let current = signal.requested();
        assert!(!gate.accepts(current, current, false));
        assert!(!gate.note_blocked_delta(&signal, current, at(270), repair));
        assert!(!gate.note_blocked_delta(&signal, current, at(329), repair));
        assert!(gate.note_blocked_delta(&signal, current, at(330), repair));
        assert_eq!(schedule.poll(&signal, at(399)), None);
        assert_eq!(schedule.poll(&signal, at(400)), Some(3));
        assert!(!gate.note_blocked_delta(&signal, current, at(610), repair));
        assert_eq!(schedule.poll(&signal, at(610)), None);
        assert_eq!(schedule.poll(&signal, at(900)), Some(4));
        assert!(!gate.accepts(current, current, false));
        assert!(gate.accepts(current, current, true));
        gate.decoded(current, current, true);
        signal.complete(current);
        assert!(gate.accepts(current, current, false));
        assert!(!gate.note_blocked_delta(&signal, current, at(910), repair));
        assert_eq!(schedule.poll(&signal, at(930)), None);
    }

    #[test]
    fn intact_deltas_without_new_damage_do_not_accelerate_periodic_retries() {
        let signal = RecoverySignal::default();
        let mut schedule = RefreshSchedule::default();
        let mut gate = DecodeGate::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let window = Duration::from_millis(60);
        assert_eq!(schedule.poll(&signal, start), Some(1));
        assert_eq!(schedule.poll(&signal, at(200)), Some(2));
        assert!(!gate.accepts(0, 0, false));
        for _ in 0..20 {
            assert!(!gate.note_blocked_delta(&signal, 0, at(210), window));
        }
        assert!(gate.note_blocked_delta(&signal, 0, at(270), window));
        assert_eq!(schedule.poll(&signal, at(400)), None);
        assert_eq!(schedule.poll(&signal, at(699)), None);
        assert_eq!(schedule.poll(&signal, at(700)), Some(3));
    }

    #[test]
    fn a_new_loss_retires_both_partial_and_completed_progress_hints() {
        let mut gate = DecodeGate::default();
        let mut schedule = RefreshSchedule::default();
        let signal = RecoverySignal::default();
        let base = Instant::now();
        let at = |ms| base + Duration::from_millis(ms);
        let repair = Duration::from_millis(60);
        assert_eq!(schedule.poll(&signal, base), Some(1));
        assert_eq!(schedule.poll(&signal, at(200)), Some(2));
        signal.request();
        assert!(!gate.accepts(1, 1, false));
        assert!(!gate.note_blocked_delta(&signal, 1, at(210), repair));
        signal.request();
        assert!(!gate.note_blocked_delta(&signal, 1, at(400), repair));
        assert!(!gate.accepts(2, 2, false));
        assert!(!gate.note_blocked_delta(&signal, 2, at(410), repair));
        assert_eq!(schedule.poll(&signal, at(410)), None);
        assert!(gate.note_blocked_delta(&signal, 2, at(470), repair));
        signal.request();
        assert_eq!(schedule.poll(&signal, at(471)), None);
        assert!(!gate.accepts(3, 3, false));
        assert!(!gate.note_blocked_delta(&signal, 3, at(500), repair));
        assert!(gate.note_blocked_delta(&signal, 3, at(560), repair));
        assert_eq!(schedule.poll(&signal, at(560)), Some(3));
    }

    #[test]
    fn a_loss_between_validation_and_decode_completion_stays_pending() {
        let signal = RecoverySignal::default();
        assert!(signal.is_waiting());
        let idr_request = signal.requested();
        signal.request(); // Loss arrives after the decoder checked its IDR.
        signal.complete(idr_request);
        assert!(signal.is_waiting());
        signal.complete(signal.requested());
        assert!(!signal.is_waiting());
    }
}

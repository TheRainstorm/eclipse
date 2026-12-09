//! Local, authenticated host reports. Only an existing diagnostics pulse and
//! the end of a media epoch read counters; capture and RTP paths do no work here.
use crate::stream_performance::{MediaPath, Metric, Recording, Report, Role, METRIC_COUNT};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use webrtc::stats::{StatsReport, StatsReportType};

struct State {
    recording: Option<Recording>,
    epoch: u64,
}
pub(crate) struct Session {
    started: Instant,
    state: Mutex<State>,
}
impl Session {
    pub(crate) fn new(id: uuid::Uuid, name: String, started_at: u64) -> Self {
        Self {
            started: Instant::now(),
            state: Mutex::new(State {
                recording: Some(Recording::with_id(Role::Host, id, name, started_at)),
                epoch: 0,
            }),
        }
    }
    pub(crate) fn finish(&self) -> Option<Report> {
        let mut state = self.state.lock().unwrap();
        let recording = state.recording.take()?;
        Some(recording.finish(
            self.started.elapsed().as_millis() as u64,
            crate::time::now_ms(),
        ))
    }
}
pub(crate) struct Epoch {
    session: Arc<Session>,
    number: u64,
    timing: Arc<crate::native_timing::HostTiming>,
    captured: Arc<AtomicU64>,
    ssrc: u32,
    encoder: watch::Receiver<String>,
    quality: watch::Receiver<uu_media::encoder::Settings>,
    previous: Mutex<Previous>,
}
struct Previous {
    at: Instant,
    captured: u64,
    sent: u64,
    bytes: Option<(Instant, u64)>,
    ended: bool,
}
/// A single sender and selected ICE pair, never a sum across audio and video.
fn network(stats: Option<&StatsReport>, ssrc: u32) -> (Option<u64>, Option<f32>) {
    let Some(stats) = stats else {
        return (None, None);
    };
    let mut pairs = stats.reports.values().filter_map(|s| match s {
        StatsReportType::CandidatePair(pair)
            if pair.nominated
                && pair.state == webrtc::ice::candidate::CandidatePairState::Succeeded =>
        {
            Some(pair)
        }
        _ => None,
    });
    let rtt = pairs
        .next()
        .filter(|p| {
            pairs.next().is_none()
                && p.responses_received > 0
                && p.current_round_trip_time.is_finite()
                && p.current_round_trip_time > 0.0
        })
        .map(|p| (p.current_round_trip_time * 1000.0) as f32);
    let bytes = stats.reports.values().find_map(|s| match s {
        StatsReportType::OutboundRTP(rtp)
            if rtp.kind == "video" && rtp.ssrc == ssrc && rtp.packets_sent > 0 =>
        {
            Some(rtp.bytes_sent)
        }
        _ => None,
    });
    (bytes, rtt)
}
impl Epoch {
    pub(crate) fn start(
        session: Arc<Session>,
        timing: Arc<crate::native_timing::HostTiming>,
        captured: Arc<AtomicU64>,
        ssrc: u32,
        encoder: watch::Receiver<String>,
        quality: watch::Receiver<uu_media::encoder::Settings>,
        path: Option<MediaPath>,
        screen: Option<String>,
    ) -> Self {
        let mut state = session.state.lock().unwrap();
        state.epoch += 1;
        let number = state.epoch;
        if let Some(recording) = state.recording.as_mut() {
            describe(recording, &quality.borrow(), &encoder.borrow());
            recording.report.screen = screen;
            recording.report.path = path;
        }
        drop(state);
        let at = Instant::now();
        Self {
            session,
            number,
            timing,
            captured,
            ssrc,
            encoder,
            quality,
            previous: Mutex::new(Previous {
                at,
                captured: 0,
                sent: 0,
                bytes: Some((at, 0)),
                ended: false,
            }),
        }
    }
    pub(crate) fn observe(&self, sent: u64, stats: Option<&StatsReport>, end: bool) {
        let mut previous = self.previous.lock().unwrap();
        if previous.ended {
            return;
        }
        previous.ended = end;
        let now = Instant::now();
        let duration = now.duration_since(previous.at);
        if duration < Duration::from_millis(1) {
            return;
        }
        let captured = self.captured.load(Ordering::Relaxed);
        let mut values = [None; METRIC_COUNT];
        let rate = |count: u64, last: u64| {
            count
                .checked_sub(last)
                .map(|n| n as f32 / duration.as_secs_f32())
        };
        values[Metric::CapturedFps.index()] = rate(captured, previous.captured);
        values[Metric::SentFps.index()] = rate(sent, previous.sent);
        let (bytes, rtt) = network(stats, self.ssrc);
        let mut bitrate_interval = None;
        if let Some(bytes) = bytes {
            if let Some((at, last)) = previous.bytes.replace((now, bytes)) {
                let interval = now.duration_since(at);
                if let Some(delta) = bytes.checked_sub(last) {
                    values[Metric::SendBitrateMbps.index()] =
                        Some(delta as f32 * 8.0 / interval.as_secs_f32() / 1_000_000.0);
                    bitrate_interval = Some(interval);
                }
            }
        }
        values[Metric::RttMs.index()] = rtt;
        if let Some(video) = self.timing.try_video_snapshot() {
            for (kind, us) in [
                (Metric::CaptureMs, video.capture_us),
                (Metric::EncodeMs, video.encode_us),
                (Metric::SendQueueMs, video.send_wait_us),
            ] {
                values[kind.index()] = Some(us as f32 / 1000.);
            }
        }
        previous.at = now;
        previous.sent = sent;
        previous.captured = captured;
        let mut state = self.session.state.lock().unwrap();
        if state.epoch != self.number {
            return;
        }
        if let Some(recording) = state.recording.as_mut() {
            let settings = *self.quality.borrow();
            describe(recording, &settings, &self.encoder.borrow());
            let resolution = (u64::from(settings.width) << 32) | u64::from(settings.height);
            recording.record_host(
                now.duration_since(self.session.started).as_millis() as u64,
                [self.number, resolution, u64::from(settings.fps)],
                values,
                duration,
                bitrate_interval,
            );
        }
    }
}

fn describe(recording: &mut Recording, settings: &uu_media::encoder::Settings, label: &str) {
    if !label.is_empty() {
        recording.report.encoder = Some(label.chars().take(160).collect());
    }
    recording.report.codec = Some(format!("{:?}", settings.codec));
    recording.report.resolution = Some([settings.width, settings.height]);
    recording.track_target_fps(settings.fps);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ending_a_connected_media_session_before_first_sample_keeps_an_empty_honest_report() {
        let id = uuid::Uuid::new_v4();
        let session = Session::new(id, "generated".into(), 1);
        let report = session.finish().unwrap();
        assert_eq!(report.id, id);
        assert_eq!(report.samples_seen, 0);
        assert!(report.samples.is_empty());
        assert!(report.summary.iter().all(|s| s.count == 0));
        assert!(session.finish().is_none());
    }
}

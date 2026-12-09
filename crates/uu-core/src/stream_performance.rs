//! Measurements from one endpoint of a connected stream. Each recording
//! keeps full-session summaries and a bounded timeline of optional observations.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod report;
mod store;
pub use store::{Entry, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaPath {
    Direct,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Metric {
    ReceivedFps,
    DecodedFps,
    PresentedFps,
    BitrateMbps,
    RttMs,
    JitterMs,
    LossPercent,
    VideoLatencyMs,
    CaptureMs,
    EncodeMs,
    DecodeMs,
    RenderMs,
    SendQueueMs,
    DecodeQueueMs,
    PresentQueueMs,
    CapturedFps,
    SentFps,
    SendBitrateMbps,
}
pub const METRIC_COUNT: usize = 18;
impl Metric {
    pub const ALL: [Self; METRIC_COUNT] = [
        Self::ReceivedFps,
        Self::DecodedFps,
        Self::PresentedFps,
        Self::BitrateMbps,
        Self::RttMs,
        Self::JitterMs,
        Self::LossPercent,
        Self::VideoLatencyMs,
        Self::CaptureMs,
        Self::EncodeMs,
        Self::DecodeMs,
        Self::RenderMs,
        Self::SendQueueMs,
        Self::DecodeQueueMs,
        Self::PresentQueueMs,
        Self::CapturedFps,
        Self::SentFps,
        Self::SendBitrateMbps,
    ];
    pub const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct MetricSummary {
    pub count: u64,
    pub mean: f64,
    pub min: f32,
    pub max: f32,
}
impl MetricSummary {
    fn record(&mut self, value: f32, fraction: f64) {
        if self.count == 0 {
            self.min = value;
            self.max = value;
        }
        self.count += 1;
        self.mean += (f64::from(value) - self.mean) * fraction;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Sample {
    pub elapsed_ms: u64,
    pub segment: u32,
    /// A bit is set if a discarded intermediate observation had no value for
    /// this metric. Plotters may connect it only to points after this gap.
    #[serde(default)]
    pub break_before: u32,
    pub values: [Option<f32>; METRIC_COUNT],
}
impl Sample {
    fn omitted_gaps(&self) -> u32 {
        self.values
            .iter()
            .enumerate()
            .fold(self.break_before, |bits, (i, v)| {
                if v.is_none() {
                    bits | (1 << i)
                } else {
                    bits
                }
            })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub id: Uuid,
    pub role: Role,
    pub device_name: String,
    pub screen: Option<String>,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub duration_ms: u64,
    pub samples_seen: u64,
    pub codec: Option<String>,
    pub encoder: Option<String>,
    pub decoder: Option<String>,
    pub decoder_device: Option<String>,
    pub resolution: Option<[u32; 2]>,
    pub target_fps: Option<u32>,
    #[serde(default)]
    pub multiple_target_fps: bool,
    pub path: Option<MediaPath>,
    pub samples: Vec<Sample>,
    pub summary: [MetricSummary; METRIC_COUNT],
}

/// Namespace verified public identities separately from saved profile IDs and
/// legacy/plugin keys. Store hashes the resulting owner before persistence.
pub fn peer_owner(id: &str) -> String {
    format!("peer:{id}")
}

pub const MAX_SAMPLES: usize = 2048;
pub struct Recording {
    pub report: Report,
    stride: u64,
    pending_gaps: u32,
    weights: [f64; METRIC_COUNT],
    generation: Option<[u64; 3]>,
    last: Option<Sample>,
}
impl Recording {
    pub fn new(device_name: String, started_at_ms: u64) -> Self {
        Self::with_id(Role::Viewer, Uuid::new_v4(), device_name, started_at_ms)
    }
    pub fn with_id(role: Role, id: Uuid, device_name: String, started_at_ms: u64) -> Self {
        Self {
            report: Report {
                role,
                id,
                device_name,
                screen: None,
                started_at_ms,
                ended_at_ms: started_at_ms,
                duration_ms: 0,
                samples_seen: 0,
                codec: None,
                encoder: None,
                decoder: None,
                decoder_device: None,
                resolution: None,
                target_fps: None,
                multiple_target_fps: false,
                path: None,
                samples: Vec::new(),
                summary: Default::default(),
            },
            stride: 1,
            pending_gaps: 0,
            weights: [0.; METRIC_COUNT],
            generation: None,
            last: None,
        }
    }
    pub fn track_target_fps(&mut self, fps: u32) {
        if fps != 0 {
            self.report.multiple_target_fps |=
                self.report.target_fps.is_some_and(|last| last != fps);
            self.report.target_fps = Some(fps);
        }
    }
    fn thin_timeline(&mut self) {
        let mut skipped = 0;
        let mut index = 0;
        self.report.samples.retain_mut(|sample| {
            let keep = index % 2 == 0;
            index += 1;
            if keep {
                sample.break_before |= std::mem::take(&mut skipped);
            } else {
                skipped |= sample.omitted_gaps();
            }
            keep
        });
        self.pending_gaps |= skipped;
        self.stride = self.stride.saturating_mul(2);
    }
    pub fn record(
        &mut self,
        elapsed_ms: u64,
        generation: [u64; 3],
        values: [Option<f32>; METRIC_COUNT],
    ) {
        self.record_weighted(elapsed_ms, generation, values, [1.; METRIC_COUNT]);
    }
    /// Counter-derived rates must be averaged over the time their counters
    /// actually covered, including the short terminal observation. RTP byte
    /// counters may have a different baseline from the frame counters.
    pub fn record_host(
        &mut self,
        elapsed_ms: u64,
        generation: [u64; 3],
        values: [Option<f32>; METRIC_COUNT],
        frame_interval: std::time::Duration,
        bitrate_interval: Option<std::time::Duration>,
    ) {
        let mut weights = [1.; METRIC_COUNT];
        weights[Metric::CapturedFps.index()] = frame_interval.as_secs_f64();
        weights[Metric::SentFps.index()] = frame_interval.as_secs_f64();
        weights[Metric::SendBitrateMbps.index()] = bitrate_interval.map_or(0., |d| d.as_secs_f64());
        self.record_weighted(elapsed_ms, generation, values, weights);
    }
    fn record_weighted(
        &mut self,
        elapsed_ms: u64,
        generation: [u64; 3],
        mut values: [Option<f32>; METRIC_COUNT],
        weights: [f64; METRIC_COUNT],
    ) {
        let previous = self.last.as_ref();
        if previous.is_some_and(|s| s.elapsed_ms >= elapsed_ms) {
            return;
        }
        let gap_ms = match self.report.role {
            Role::Viewer => 5_000,
            Role::Host => 12_000,
        };
        let new_segment = self.generation != Some(generation)
            || previous.is_some_and(|p| elapsed_ms.saturating_sub(p.elapsed_ms) > gap_ms);
        let segment = previous.map_or(0, |s| s.segment + u32::from(new_segment));
        self.generation = Some(generation);
        for (i, value) in values.iter_mut().enumerate() {
            *value = value.filter(|v| v.is_finite() && *v >= 0. && weights[i] > 0.);
            if let Some(v) = value {
                self.weights[i] += weights[i];
                self.report.summary[i].record(*v, weights[i] / self.weights[i]);
            }
        }
        let ordinal = self.report.samples_seen;
        self.report.samples_seen += 1;
        if ordinal.is_multiple_of(self.stride) && self.report.samples.len() >= MAX_SAMPLES {
            self.thin_timeline();
        }
        let sample = Sample {
            elapsed_ms,
            segment,
            values,
            break_before: self.pending_gaps,
        };
        if ordinal.is_multiple_of(self.stride) {
            self.report.samples.push(sample.clone());
            self.pending_gaps = 0;
        } else {
            self.pending_gaps = sample.omitted_gaps();
        }
        self.last = Some(sample);
    }
    pub fn finish(mut self, duration_ms: u64, ended_at_ms: u64) -> Report {
        self.report.duration_ms = duration_ms;
        self.report.ended_at_ms = ended_at_ms;
        if let Some(mut last) = self.last {
            if self
                .report
                .samples
                .last()
                .is_none_or(|sample| sample.elapsed_ms != last.elapsed_ms)
            {
                if self.report.samples.len() == MAX_SAMPLES {
                    last.break_before |= self.report.samples.pop().unwrap().omitted_gaps();
                }
                self.report.samples.push(last);
            }
        }
        self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scheduler_jitter_preserves_host_segments_and_a_long_pause_breaks_them() {
        let mut rec = Recording::with_id(Role::Host, Uuid::new_v4(), "Generated".into(), 1);
        for ms in [0, 5_010, 10_100, 24_000] {
            rec.record(ms, [0; 3], [None; METRIC_COUNT]);
        }
        assert_eq!(
            rec.report
                .samples
                .iter()
                .map(|s| s.segment)
                .collect::<Vec<_>>(),
            [0, 0, 0, 1]
        );
    }

    #[test]
    fn missing_metric_breaks_survive_repeated_thinning_and_the_final_sample() {
        let rtt = Metric::RttMs.index();
        for (end, gap) in [(2048, 1001), (8198, 1001), (8190, 8189)] {
            let mut rec = Recording::new("Generated".into(), 0);
            for ms in 0..=end {
                let mut values = [Some(1.); METRIC_COUNT];
                if ms == gap {
                    values[rtt] = None;
                }
                rec.record(ms, [0; 3], values);
            }
            let report = rec.finish(end, end);
            let next = report.samples.iter().find(|s| s.elapsed_ms > gap).unwrap();
            assert_eq!(next.break_before, 1u32 << rtt);
            assert_eq!(report.summary[rtt].count, end);
            assert!(report.samples.len() <= MAX_SAMPLES);
        }
    }

    #[test]
    fn observed_target_changes_persist_and_legacy_fixed_target_reports_still_open() {
        let mut rec = Recording::new("Generated".into(), 0);
        for fps in [0, 60, 0, 60] {
            rec.track_target_fps(fps);
        }
        assert_eq!(rec.report.target_fps, Some(60));
        assert!(!rec.report.multiple_target_fps);
        rec.track_target_fps(120);
        rec.track_target_fps(60);
        assert!(rec.report.multiple_target_fps);
        assert_eq!(rec.report.target_fps, Some(60));
        rec.record(1, [0; 3], [None; METRIC_COUNT]);
        let mut json = serde_json::to_value(rec.finish(2, 2)).unwrap();
        json.as_object_mut().unwrap().remove("multiple_target_fps");
        json["samples"][0]
            .as_object_mut()
            .unwrap()
            .remove("break_before");
        let legacy: Report = serde_json::from_value(json).unwrap();
        assert!(!legacy.multiple_target_fps);
        assert_eq!(legacy.samples[0].break_before, 0);
    }

    #[test]
    fn host_counter_means_weight_each_actual_interval_but_rtt_means_weight_observations() {
        use std::time::Duration;
        let mut rec = Recording::with_id(Role::Host, Uuid::new_v4(), "Generated".into(), 0);
        for (ms, frames, mbps, bitrate_ms, rtt) in
            [(5000, 60., 10., 5000, 8.), (100, 0., 30., 400, 12.)]
        {
            let mut values = [None; METRIC_COUNT];
            for (metric, x) in [
                (Metric::CapturedFps, frames),
                (Metric::SentFps, frames),
                (Metric::SendBitrateMbps, mbps),
                (Metric::RttMs, rtt),
            ] {
                values[metric.index()] = Some(x);
            }
            let at = if ms == 5000 { 5000 } else { 5100 };
            rec.record_host(
                at,
                [0; 3],
                values,
                Duration::from_millis(ms),
                Some(Duration::from_millis(bitrate_ms)),
            );
        }
        let summary = rec.finish(5100, 5100).summary;
        assert!((summary[Metric::CapturedFps.index()].mean - 60. * 5. / 5.1).abs() < 1e-5);
        assert!((summary[Metric::SendBitrateMbps.index()].mean - (50. + 12.) / 5.4).abs() < 1e-5);
        assert_eq!(
            (
                summary[Metric::SentFps.index()].min,
                summary[Metric::SentFps.index()].max
            ),
            (0., 60.)
        );
        assert_eq!(summary[Metric::RttMs.index()].mean, 10.);
        assert_eq!(summary[Metric::RttMs.index()].count, 2);
    }

    #[test]
    fn long_sessions_keep_full_summary_and_both_timeline_endpoints_without_bridging_gaps() {
        let mut rec = Recording::new("Generated".into(), 1000);
        for i in 0..8199 {
            let mut values = [None; METRIC_COUNT];
            values[0] = Some(i as f32);
            values[2] = Some(f32::NAN);
            rec.record(
                i * 1000 + u64::from(i > 4000) * 9000,
                [0, u64::from(i > 1000), 0],
                values,
            );
        }
        let report = rec.finish(9_000_000, 9_001_000);
        assert!(report.samples.len() <= MAX_SAMPLES);
        assert_eq!(report.samples_seen, 8199);
        assert_eq!(
            (
                report.summary[0].count,
                report.summary[0].mean,
                report.summary[0].max
            ),
            (8199, 4099., 8198.)
        );
        assert_eq!(report.summary[2].count, 0);
        assert_eq!(report.samples[0].elapsed_ms, 0);
        assert_eq!(report.samples.last().unwrap().values[0], Some(8198.));
        assert_eq!(report.samples.last().unwrap().segment, 2);
    }
}

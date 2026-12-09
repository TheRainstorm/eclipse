//! Sample the existing GUI measurements once per second. Parked views only
//! read cheap receiver counters; their hidden windows have no render sample.
use crate::{sessions::ConnectionTarget, stream_statistics::ReportSink};
use std::{
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};
use uu_core::{
    device_book::{Book, Destination},
    stream_performance::{MediaPath, Metric, Recording, METRIC_COUNT},
};

#[derive(Default)]
pub(super) struct State {
    pub sink: ReportSink,
    armed: bool,
    pub internet_profile: Option<String>,
    active: Option<Active>,
}
struct Active {
    device: String,
    recording: Recording,
    start: Instant,
    last: Option<Instant>,
    decoded: Option<u64>,
}
impl State {
    pub fn arm(&mut self) {
        self.armed = true;
    }
    pub fn finish(&mut self) {
        self.armed = false;
        self.internet_profile = None;
        if let Some(active) = self.active.take() {
            let duration = active.start.elapsed().as_millis() as u64;
            self.sink.finish(
                active.device,
                active.recording.finish(duration, uu_core::time::now_ms()),
            );
        }
    }
}

fn clean_label(text: &str) -> Option<String> {
    let value: String = text.chars().filter(|c| !c.is_control()).take(96).collect();
    let text = value.trim();
    let host_port = text
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
    if text.is_empty()
        || host_port
        || text.contains(['@', '/', '\\'])
        || text.contains("://")
        || text.parse::<std::net::IpAddr>().is_ok()
        || text.parse::<std::net::SocketAddr>().is_ok()
    {
        return None;
    }
    Some(text.to_owned())
}

/// Assistance uses a consumed one-time ticket, rather than a NativeProfile.
/// Match its already validated route to exactly one saved device. Secrets
/// and routing addresses never leave this lookup.
pub(super) fn internet_profile(
    book: &Book,
    settings: &uu_core::internet::Settings,
) -> Option<String> {
    if let Some(id) = &settings.profile {
        return book.device(id).ok().map(|p| p.id.clone());
    }
    if settings.assistance.is_none() {
        return None;
    }
    saved_assistance(
        book,
        &settings.server,
        &settings.device,
        settings.expected_peer.as_deref(),
    )
}
fn saved_assistance(
    book: &Book,
    server: &str,
    target: &str,
    expected: Option<&str>,
) -> Option<String> {
    let mut matches = book.devices.iter().filter(|p| {
        p.redirect.is_none()
            && !p.peer.as_deref().zip(expected).is_some_and(|(a, b)| a != b)
            && p.routes.iter().any(|r| {
                matches!(&r.destination,Destination::Assistance{service,device}
            if device==target && book.service(service).is_ok_and(|s|s.address==server))
            })
    });
    let id = matches.next()?.id.clone();
    matches.next().is_none().then_some(id)
}

impl crate::App {
    pub(super) fn begin_stream_report(&mut self) {
        if !self.performance.armed || !self.performance.sink.enabled() {
            return;
        }
        let Some(h) = self.controller.as_ref() else {
            return;
        };
        let connected = h.stats.native_progress.first_connected();
        if connected.is_none()
            && !self.recorded_connection
            && h.stats.control_open.load(Relaxed) == 0
        {
            return;
        }
        self.performance.armed = false;
        let Some(target) = &self.stream_target else {
            return;
        };
        let book = &self.workspace.book;
        let id = match target.connection.base() {
            ConnectionTarget::NativeProfile { id, .. } => Some(id.clone()),
            ConnectionTarget::NativeInternet(_) => self.performance.internet_profile.clone(),
            _ => None,
        };
        let host = h.stats.native_progress.host();
        let peer = host.map(|host| host.id());
        let saved = id
            .as_ref()
            .and_then(|id| book.device(id).ok())
            .filter(|p| {
                !p.peer
                    .as_ref()
                    .zip(peer.as_ref())
                    .is_some_and(|(saved, actual)| saved != actual)
            })
            .or_else(|| {
                peer.as_deref().and_then(|id| {
                    book.devices
                        .iter()
                        .find(|p| p.redirect.is_none() && p.peer.as_deref() == Some(id))
                })
            });
        let fallback = crate::stream_statistics::device(target);
        let name = saved
            .and_then(|p| clean_label(&p.name))
            .or_else(|| host.and_then(|host| clean_label(&host.name)))
            // Plugins may default the display alias to their opaque route
            // identity. Only a distinct alias can be used as a report label.
            .or_else(|| match target.connection.base() {
                ConnectionTarget::Plugin { identity, .. } if target.alias == *identity => None,
                _ => clean_label(&target.alias),
            })
            .unwrap_or_else(|| uu_i18n::text("串流").into());
        let start = connected.unwrap_or_else(Instant::now);
        let started_at = uu_core::time::now_ms().saturating_sub(start.elapsed().as_millis() as u64);
        let recording = Recording::new(name, started_at);
        let device = saved
            .map(|saved| saved.id.clone())
            .or_else(|| peer.as_deref().map(uu_core::stream_performance::peer_owner))
            .or(id)
            .or_else(|| fallback.map(|(id, _)| id))
            .unwrap_or_else(|| format!("session:{}", recording.report.id));
        self.performance.active = Some(Active {
            device,
            recording,
            start,
            last: None,
            decoded: None,
        });
    }
    pub(super) fn finish_stream_report(&mut self) {
        self.begin_stream_report();
        self.performance.finish();
    }
    pub(super) fn sample_stream_report(&mut self, view: Option<&eframe::egui::Context>) {
        let Some(active) = self.performance.active.as_mut() else {
            return;
        };
        let now = Instant::now();
        if active
            .last
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
        {
            return;
        }
        let Some(h) = self.controller.as_ref() else {
            return;
        };
        let s = &h.stats;
        let decoded = s.decoded_total.load(Relaxed);
        let decoding = decoded > 0 && active.decoded.is_none_or(|d| d != decoded);
        active.decoded = Some(decoded);
        active.last = Some(now);
        let mut values = [None; METRIC_COUNT];
        let mut set = |metric: Metric, value: Option<f32>| values[metric.index()] = value;
        // Rates and original RTP loss are published by the same receiver
        // interval. A fresh interval can genuinely measure zero FPS, even
        // when no new frame arrived. Initial/reset/stale rates remain absent.
        if let Ok(loss) = s.network_loss.try_lock() {
            if let Some(window) = loss.as_ref().filter(|window| window.fresh()) {
                set(Metric::ReceivedFps, Some(s.src_fps()));
                set(Metric::DecodedFps, Some(s.dec_fps()));
                set(
                    Metric::BitrateMbps,
                    Some(s.bitrate_kbps.load(Relaxed) as f32 / 1000.),
                );
                set(
                    Metric::LossPercent,
                    window.loss_ppm.map(|ppm| ppm as f32 / 10_000.),
                );
            }
        }
        if decoding {
            set(Metric::DecodeMs, Some(s.decode_ms()));
        }
        let wall = uu_core::time::now_ms();
        let updated = s.rtt_updated_ms.load(Relaxed);
        if updated != 0 && wall.saturating_sub(updated) < 5000 {
            set(Metric::RttMs, Some(s.rtt_us.load(Relaxed) as f32 / 1000.));
            set(
                Metric::JitterMs,
                Some(s.rtt_deviation_us.load(Relaxed) as f32 / 1000.),
            );
        }
        let epoch = s.native_media_epoch.load(Relaxed);
        let mut generation = [epoch, u64::from(self.selected_track), 0];
        active
            .recording
            .track_target_fps(s.configured_fps.load(Relaxed));
        let meta = &mut active.recording.report;
        if view.is_some_and(|ctx| {
            self.active_session
                && !self.boss_hidden
                && !ctx.input(|i| i.viewport().minimized.unwrap_or(false))
        }) {
            let m = self.hud_cache.latest();
            if self.last_fps.elapsed() < Duration::from_secs(1) {
                set(Metric::PresentedFps, m.fps[2]);
            }
            set(Metric::VideoLatencyMs, m.video_mean_ms());
            set(Metric::CaptureMs, m.process[0]);
            set(Metric::EncodeMs, m.process[1]);
            if decoding {
                set(Metric::RenderMs, m.process[3]);
            }
            set(Metric::SendQueueMs, m.queues[0]);
            if decoding {
                set(Metric::DecodeQueueMs, m.queues[1]);
                set(Metric::PresentQueueMs, m.queues[2]);
            }
            generation[2] = m.video_e2e.as_ref().map_or(0, |v| v.generation);
            if let Some(label) = clean_label(&m.codec) {
                meta.codec = Some(label);
            }
            if let Some(label) = clean_label(&m.backend) {
                meta.decoder = Some(label);
            }
            if let Some(label) = m.decoder_device.as_deref().and_then(clean_label) {
                meta.decoder_device = Some(label);
            }
        }
        let (w, h) = s.res();
        if w > 0 && h > 0 {
            meta.resolution = Some([w, h]);
        }
        if let Some(path) = s.connection.selected_relay() {
            meta.path = Some(if path {
                MediaPath::Relay
            } else {
                MediaPath::Direct
            });
        }
        if let Some(id) = self.displays.selected {
            if let Ok(screens) = s.remote_screens.try_lock() {
                if let Some(screen) = screens.screens.iter().find(|s| s.id == id) {
                    let number = self.displays.layout.number_for(screen);
                    meta.screen = Some(uu_i18n::format!("显示屏 {number}"));
                }
            }
        }
        active.recording.record(
            now.duration_since(active.start).as_millis() as u64,
            generation,
            values,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_assistance_requires_matching_scope_and_never_uses_alias_or_password() {
        use uu_core::device_book::{Profile, Service};
        let mut book = Book::default();
        book.services.push(Service {
            id: "service".into(),
            name: "Generated".into(),
            address: "wss://example.invalid".into(),
            insecure_skip_verify: false,
            token_file: "unused".into(),
            certificate: None,
            host_enabled: false,
            published_name: String::new(),
        });
        let mut profile = Profile::new(
            "Generated",
            Destination::Assistance {
                service: "service".into(),
                device: "generated-id".into(),
            },
        );
        profile.peer = Some("a".repeat(64));
        book.devices.push(profile.clone());
        let lookup = |b: &Book, server: &str, expected: Option<&str>| {
            saved_assistance(b, server, "generated-id", expected)
        };
        assert_eq!(
            lookup(&book, "wss://example.invalid", None).as_deref(),
            Some(profile.id.as_str())
        );
        assert!(lookup(&book, "wss://other.invalid", None).is_none());
        assert!(lookup(&book, "wss://example.invalid", Some(&"b".repeat(64))).is_none());
        let mut other = profile.clone();
        other.id = uuid::Uuid::new_v4().to_string();
        book.devices.push(other);
        assert!(lookup(&book, "wss://example.invalid", None).is_none());
        for value in [
            "wss://example.invalid/?token=fixture",
            "owner@example.invalid",
            "192.0.2.1:1234",
            "example.invalid:1234",
            "/tmp/fixture",
        ] {
            assert!(clean_label(value).is_none());
        }
    }
    #[test]
    fn two_screens_and_reconnects_archive_once_each_and_flush_on_workspace_exit() {
        let dir =
            std::env::temp_dir().join(format!("eclipse-viewer-reports-{}", uuid::Uuid::new_v4()));
        let tracker =
            crate::stream_statistics::Tracker::new(Some(dir.join("stream-statistics.json")));
        let mut state = State {
            sink: tracker.report_sink(),
            ..Default::default()
        };
        let mut ids = Vec::new();
        for i in 0..3 {
            let rec = Recording::new("Generated".into(), 1000 + i);
            ids.push(rec.report.id);
            state.active = Some(Active {
                device: "saved".into(),
                recording: rec,
                start: Instant::now(),
                last: None,
                decoded: None,
            });
            state.finish();
            state.finish();
        }
        drop(tracker);
        let store = uu_core::stream_performance::Store::new(dir.join("stream-reports"));
        let recent = store.recent("saved").unwrap();
        assert_eq!(
            recent.iter().map(|r| r.id).collect::<Vec<_>>(),
            ids.into_iter().rev().collect::<Vec<_>>()
        );
        assert!(recent
            .iter()
            .all(|r| r.samples_seen == 0 && r.rtt_ms.is_none()));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

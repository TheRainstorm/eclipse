//! Read a device's history only while its details are visible. Generating the
//! offline report is a separate, explicit action and never runs on the UI thread.
use crate::report_view::{background, receive};
use eframe::egui;
use std::{
    path::PathBuf,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};
use uu_core::{
    device_book::Book,
    stream_performance::{Entry, Store},
    Config,
};
use uu_plugin_sdk::ui::{icon_button, Icon};
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Recent {
    source: Option<(PathBuf, Option<String>)>,
    entries: Vec<Entry>,
    read: Option<Receiver<anyhow::Result<Vec<Entry>>>>,
    open: Option<(Uuid, Receiver<anyhow::Result<()>>)>,
    next: Option<Instant>,
    loaded: bool,
    read_error: Option<String>,
    open_error: Option<String>,
}

impl Recent {
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        config: &Config,
        book: &Book,
        device: Option<&str>,
    ) {
        let directory = config.at("stream-reports");
        if !self
            .source
            .as_ref()
            .is_some_and(|(dir, id)| dir == &directory && id.as_deref() == device)
        {
            *self = Self {
                source: Some((directory.clone(), device.map(str::to_owned))),
                ..Default::default()
            };
        }
        if let Some(result) = self.read.as_ref().and_then(receive) {
            self.read = None;
            self.loaded = true;
            self.next = Some(Instant::now() + Duration::from_secs(15));
            self.read_error = match result {
                Ok(entries) => {
                    self.entries = entries;
                    None
                }
                Err(error) => Some(error.to_string()),
            };
        }
        if let Some(result) = self.open.as_ref().and_then(|(_, rx)| receive(rx)) {
            self.open = None;
            match result {
                Ok(()) => {}
                Err(error) => self.open_error = Some(error.to_string()),
            }
        }
        ui.horizontal(|ui| {
            ui.strong(uu_i18n::text("最近串流"));
            if icon_button(ui, Icon::Refresh, uu_i18n::text("刷新串流记录")).clicked() {
                self.next = None;
            }
        });
        if self.read.is_none() && self.next.is_none_or(|at| Instant::now() >= at) {
            let store = Store::new(directory.clone());
            self.read = Some(if let Some(device) = device {
                let store = store.with_aliases(book, device);
                let key = device.to_owned();
                background(ui.ctx(), move || store.recent(&key))
            } else {
                background(ui.ctx(), move || store.recent_viewer())
            });
        }
        if let Some(next) = self.next.filter(|_| self.read.is_none()) {
            ui.ctx()
                .request_repaint_after(next.saturating_duration_since(Instant::now()));
        }
        if let Some(error) = self.open_error.as_ref().or(self.read_error.as_ref()) {
            ui.colored_label(
                crate::theme::palette(ui.visuals()).danger,
                uu_i18n::format!("串流报告不可用：{}", error),
            );
        }
        if self.entries.is_empty() {
            if self.read_error.is_none() {
                ui.weak(uu_i18n::text(if !self.loaded {
                    "正在读取串流记录…"
                } else if device.is_some() {
                    "这台设备的串流结束后，可在这里查看性能报告。"
                } else {
                    "串流结束后，可在这里查看性能报告。"
                }));
            }
            return;
        }

        let pending = self.open.as_ref().map(|(id, _)| *id);
        let mut clicked = None;
        let mut rows = |ui: &mut egui::Ui, entries: &[Entry]| {
            for entry in entries {
                ui.push_id(entry.id, |ui| {
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(crate::connection_history_ui::timestamp(entry.started_at_ms));
                        if device.is_none() && !entry.device_name.is_empty() {
                            ui.label(&entry.device_name);
                        }
                        if let Some(screen) = entry.screen.as_ref().filter(|s| !s.is_empty()) {
                            ui.label(screen);
                        }
                        ui.weak(crate::stream_statistics::duration(entry.duration_ms));
                        let label = if pending == Some(entry.id) {
                            "生成报告中…"
                        } else {
                            "查看报告"
                        };
                        if ui
                            .add_enabled(
                                pending.is_none(),
                                crate::theme::secondary_button(uu_i18n::text(label)).small(),
                            )
                            .clicked()
                        {
                            clicked = Some(entry.id);
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if let Some([w, h]) = entry.resolution {
                            ui.weak(format!("{w} × {h}"));
                        }
                        if let Some(fps) = entry.presented_fps {
                            ui.weak(uu_i18n::format!("画面提交 {:.1} FPS", fps));
                        }
                        if let Some(rtt) = entry.rtt_ms {
                            ui.weak(format!("RTT {rtt:.1} ms"));
                        }
                        if entry.samples_seen == 0 {
                            ui.weak(uu_i18n::text("无有效性能采样"));
                        }
                    });
                });
            }
        };
        let (latest, older) = self.entries.split_at(self.entries.len().min(3));
        rows(ui, latest);
        if !older.is_empty() {
            egui::CollapsingHeader::new(uu_i18n::format!("更早的连接（{}）", older.len()))
                .id_salt(("older-stream-reports", device))
                .show(ui, |ui| rows(ui, older));
        }
        if let Some(id) = clicked {
            self.open_error = None;
            let store = match device {
                Some(id) => Store::new(directory).with_aliases(book, id),
                None => Store::new(directory),
            };
            let key = device.map(str::to_owned);
            let ctx = ui.ctx().clone();
            self.open = Some((
                id,
                background(ui.ctx(), move || {
                    let report = match key {
                        Some(key) => store.load(&key, id)?,
                        None => store.load_viewer_by_id(id)?,
                    };
                    crate::report_view::open_report(&ctx, &report)
                }),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::stream_performance::{Metric, Recording, METRIC_COUNT};

    #[test]
    fn details_read_the_selected_devices_summary_and_never_render_html_on_visit() {
        let root = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: root.path().join("data"),
            state_dir: root.path().join("state"),
            signaling_host: String::new(),
        };
        let store = Store::new(config.at("stream-reports"));
        let mut rec = Recording::new("Test display".into(), 10_000);
        let mut values = [None; METRIC_COUNT];
        values[Metric::PresentedFps.index()] = Some(58.5);
        rec.record(1_000, [0; 3], values);
        let report = rec.finish(2_000, 12_000);
        store.save("device-a", &report).unwrap();

        let ctx = egui::Context::default();
        let book = Book::default();
        let mut view = Recent::default();
        for (device, expected) in [(Some("device-a"), 1), (Some("device-b"), 0), (None, 1)] {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let _ = ctx.run(Default::default(), |ctx| {
                    egui::CentralPanel::default()
                        .show(ctx, |ui| view.show(ui, &config, &book, device));
                });
                if view.loaded {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(view.read_error.is_none(), "{:?}", view.read_error);
            assert_eq!(view.entries.len(), expected);
            if let Some(first) = view.entries.first() {
                assert_eq!(first.id, report.id);
                assert_eq!(first.presented_fps, Some(58.5));
                assert_eq!(first.rtt_ms, None);
            }
        }
        assert!(std::fs::read_dir(config.at("stream-reports"))
            .unwrap()
            .all(|entry| entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|ext| ext != "html")));
    }
}

//! Local reports are discovered in one small batch for a visible history
//! revision. Opening one never blocks the UI or touches the remote stream.
use crate::report_view::{background, receive};
use anyhow::{ensure, Result};
use eframe::egui;
use std::{collections::HashSet, sync::mpsc};
use uu_core::{
    connection_history::Record,
    stream_performance::{Report, Role, Store},
};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) enum Source {
    Local(Store),
    #[cfg(windows)]
    Service(String),
}

impl Source {
    fn index(&self) -> Result<Vec<Uuid>> {
        match self {
            Self::Local(store) => store.host_ids(),
            #[cfg(windows)]
            Self::Service(profile) => {
                use anyhow::Context;
                use uu_core::service_admin::{Request, Response};
                match runtime()?
                    .block_on(service(profile, Request::HostReportIndex))
                    .context(uu_i18n::text("请更新并重启后台服务以读取性能报告。"))?
                {
                    Response::HostReportIndex { ids }
                        if ids.len() <= uu_core::connection_history::LIMIT =>
                    {
                        Ok(ids)
                    }
                    Response::Error { message } => anyhow::bail!("{message}"),
                    _ => anyhow::bail!("{}", uu_i18n::text("请更新并重启后台服务以读取性能报告。")),
                }
            }
        }
    }
    fn load(&self, peer: &str, id: Uuid) -> Result<Report> {
        let report = match self {
            Self::Local(store) => store.load_host(peer, id)?,
            #[cfg(windows)]
            Self::Service(profile) => {
                runtime()?.block_on(uu_core::service_admin::performance::fetch(id, |r| {
                    service(profile, r)
                }))?
            }
        };
        ensure!(
            report.role == Role::Host && report.id == id,
            "invalid host performance report ownership"
        );
        Ok(report)
    }
}

#[cfg(windows)]
fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

#[cfg(windows)]
async fn service(
    profile: &str,
    req: uu_core::service_admin::Request,
) -> Result<uu_core::service_admin::Response> {
    use uu_core::service_admin::{windows::request_owner, Request};
    request_owner(Request::Scoped {
        profile: profile.to_owned(),
        request: Box::new(req),
    })
    .await
}

type Job<T> = mpsc::Receiver<Result<T>>;

#[derive(Default)]
pub(super) struct Reports {
    available: HashSet<Uuid>,
    revision: Option<u64>,
    index: Option<Job<Vec<Uuid>>>,
    open: Option<Job<()>>,
    open_error: Option<String>,
    index_error: Option<String>,
}

impl Reports {
    pub(super) fn invalidate(&mut self) {
        self.revision = None;
        self.index = None;
        self.available.clear();
        self.open_error = None;
        self.index_error = None;
    }
    pub(super) fn update(
        &mut self,
        ctx: &egui::Context,
        source: Option<&Source>,
        revision: Option<u64>,
    ) {
        if let Some(result) = self.open.as_ref().and_then(receive) {
            self.open = None;
            self.open_error = result.err().map(|e| format!("{e:#}"));
        }
        let (Some(source), Some(revision)) = (source, revision) else {
            if self.revision.is_some() {
                self.invalidate();
            }
            return;
        };
        if let Some(result) = self.index.as_ref().and_then(receive) {
            self.index = None;
            match result {
                Ok(ids) => {
                    self.index_error = None;
                    self.available = ids.into_iter().collect();
                }
                Err(error) => {
                    self.available.clear();
                    self.index_error = Some(format!("{error:#}"));
                }
            }
        }
        if self.index.is_none() && self.revision != Some(revision) {
            let source = source.clone();
            self.index = Some(background(ctx, move || source.index()));
            self.revision = Some(revision);
        }
    }
    pub(super) fn status(&self, ui: &mut egui::Ui) {
        if let Some(error) = self.open_error.as_ref().or(self.index_error.as_ref()) {
            ui.colored_label(crate::theme::palette(ui.visuals()).danger, error);
        }
        if self.open.is_some() {
            ui.weak(uu_i18n::text("正在打开性能报告…"));
        }
    }
    pub(super) fn button(&mut self, ui: &mut egui::Ui, record: &Record, source: Option<&Source>) {
        let Some(source) = source else {
            return;
        };
        let Ok(id) = Uuid::parse_str(&record.id) else {
            return;
        };
        if record.connected_at.is_none() || !self.available.contains(&id) {
            return;
        }
        if ui
            .add_enabled(
                self.open.is_none(),
                crate::theme::secondary_button(uu_i18n::text("查看性能报告")).small(),
            )
            .clicked()
        {
            let source = source.clone();
            let peer = record.peer.clone();
            let ctx = ui.ctx().clone();
            self.open_error = None;
            self.open = Some(background(ui.ctx(), move || {
                crate::report_view::open_report(&ctx, &source.load(&peer, id)?)
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::connection_history::{Outcome, Source as Entrance};
    #[test]
    fn report_button_is_visible_only_for_a_connected_row_with_an_indexed_report() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::Local(Store::new(dir.path()));
        let archived = Uuid::new_v4();
        let pre_media = Uuid::new_v4();
        let legacy = Uuid::new_v4();
        let mut reports = Reports {
            available: [archived, pre_media].into_iter().collect(),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for (id, connected_at) in
                    [(archived, Some(1)), (pre_media, None), (legacy, Some(1))]
                {
                    let row = Record {
                        id: id.to_string(),
                        peer: "generated".into(),
                        name: "fixture".into(),
                        source: Entrance::Other,
                        address: None,
                        requested_at: 0,
                        connected_at,
                        ended_at: Some(2),
                        outcome: Outcome::Disconnected,
                    };
                    reports.button(ui, &row, Some(&source));
                }
            });
        });
        let buttons = output
            .shapes
            .iter()
            .filter(|s| {
                matches!(&s.shape,egui::Shape::Text(t)
            if t.galley.text()==uu_i18n::text("查看性能报告"))
            })
            .count();
        assert_eq!(buttons, 1);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    }
}

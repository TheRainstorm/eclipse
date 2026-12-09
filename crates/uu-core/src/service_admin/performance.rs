//! Bounded, profile-scoped local service transfer. Report bodies are requested
//! only when a local user opens one finished history record.
use crate::stream_performance::{Report, Role, Sample, MAX_SAMPLES};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const PAGE: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    id: Uuid,
    offset: usize,
    total: usize,
    header: Option<Box<Report>>,
    samples: Vec<Sample>,
}
impl Page {
    fn from_report(report: &Report, offset: usize) -> Result<Self> {
        let total = report.samples.len();
        ensure!(
            report.role == Role::Host
                && total <= MAX_SAMPLES
                && offset.is_multiple_of(PAGE)
                && (offset < total || offset == 0 && total == 0),
            "invalid host performance report page"
        );
        let samples = report.samples[offset..total.min(offset + PAGE)].to_vec();
        let id = report.id;
        Ok(Self {
            id,
            offset,
            total,
            samples,
            header: (offset == 0).then(|| {
                let mut header = report.clone();
                header.samples = Vec::new();
                Box::new(header)
            }),
        })
    }
}
/// A single protected history owner serves immutable copies. Keep at most one
/// validated timeline between consecutive pages; stream and history writers
/// never acquire this mutex.
pub struct Transfer {
    history: crate::connection_history::History,
    current: std::sync::Mutex<Option<(String, Report)>>,
}
impl Transfer {
    pub fn new(history: crate::connection_history::History) -> Self {
        Self {
            history,
            current: Default::default(),
        }
    }
    pub fn page(&self, id: Uuid, offset: usize) -> Result<Page> {
        let peer = self
            .history
            .performance_peer(id)
            .context(uu_i18n::text("这次连接没有可用的性能记录"))?;
        let mut current = self.current.lock().unwrap();
        if offset == 0
            || current
                .as_ref()
                .is_none_or(|(owner, report)| owner != &peer || report.id != id)
        {
            *current = Some((peer, self.history.performance(id)?));
        }
        let page = Page::from_report(&current.as_ref().context("missing host report")?.1, offset)?;
        if page.offset + page.samples.len() == page.total {
            current.take();
        }
        Ok(page)
    }
}
/// A response cannot declare an unbounded transfer or substitute a report.
pub async fn fetch<F, Fut>(id: Uuid, mut read: F) -> Result<Report>
where
    F: FnMut(super::Request) -> Fut,
    Fut: std::future::Future<Output = Result<super::Response>>,
{
    let mut report = None;
    let mut offset = 0;
    let mut expected_total = None;
    loop {
        let page = match read(super::Request::HostReport { id, offset }).await? {
            super::Response::HostReport { page } => page,
            super::Response::Error { message } => anyhow::bail!("{message}"),
            _ => anyhow::bail!("{}", uu_i18n::text("请更新并重启后台服务以读取性能报告。")),
        };
        ensure!(
            page.id == id
                && page.offset == offset
                && page.total <= MAX_SAMPLES
                && page.total >= offset
                && page.samples.len() == PAGE.min(page.total - offset)
                && expected_total.is_none_or(|total| total == page.total),
            "invalid host performance report page"
        );
        expected_total = Some(page.total);
        if offset == 0 {
            let header = page
                .header
                .context("missing host performance report header")?;
            ensure!(
                header.id == id && header.role == Role::Host && header.samples.is_empty(),
                "invalid host performance report header"
            );
            report = Some(*header);
        } else {
            ensure!(
                page.header.is_none(),
                "duplicate host performance report header"
            );
        }
        let assembled = report
            .as_mut()
            .context("missing host performance report header")?;
        assembled.samples.extend(page.samples);
        offset = assembled.samples.len();
        if offset == page.total {
            return Ok(report.unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_admin::{Request, Response};
    use crate::stream_performance::{Recording, METRIC_COUNT};
    use std::future::ready;

    fn report(n: usize) -> Report {
        let mut recording = Recording::with_id(Role::Host, Uuid::new_v4(), "generated".into(), 0);
        for i in 1..=n {
            recording.record(i as u64, [1, 0, 0], [Some(f32::MAX); METRIC_COUNT]);
        }
        recording.finish(n as u64, n as u64)
    }
    #[tokio::test]
    async fn host_report_round_trips_framed_pages_without_exceeding_owner_pipe_limit() {
        for count in [0, 1, PAGE, PAGE + 1, MAX_SAMPLES] {
            let original = report(count);
            let id = original.id;
            let mut calls = 0;
            let copy = fetch(id, |req| {
                let Request::HostReport { id: asked, offset } = req else {
                    panic!("expected host report request")
                };
                assert_eq!(asked, id);
                assert_eq!(offset, calls * PAGE);
                calls += 1;
                let response = Response::HostReport {
                    page: Page::from_report(&original, offset).unwrap(),
                };
                let frame = serde_json::to_vec(&response).unwrap();
                assert!(frame.len() < super::super::MAX_MESSAGE);
                ready(Ok(serde_json::from_slice(&frame).unwrap()))
            })
            .await
            .unwrap();
            assert_eq!(calls, count.div_ceil(PAGE).max(1));
            let unpaged: Report =
                serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
            assert_eq!(
                serde_json::to_value(copy).unwrap(),
                serde_json::to_value(unpaged).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn host_report_rejects_changed_identity_offsets_size_and_role() {
        let original = report(PAGE + 1);
        let id = original.id;
        for invalid in 0..5 {
            let result = fetch(id, |req| {
                let Request::HostReport { offset, .. } = req else {
                    panic!("expected host report request")
                };
                let mut page = Page::from_report(&original, offset).unwrap();
                match invalid {
                    0 => page.id = Uuid::new_v4(),
                    1 if offset > 0 => page.offset = 0,
                    2 => page.total = MAX_SAMPLES + 1,
                    3 if offset == 0 => page.header.as_mut().unwrap().role = Role::Viewer,
                    4 if offset > 0 => page.samples.clear(),
                    _ => {}
                }
                ready(Ok(Response::HostReport { page }))
            })
            .await;
            assert!(result.is_err());
        }
        assert!(Page::from_report(&original, 1).is_err());
        assert!(Page::from_report(&original, PAGE * 2).is_err());
    }

    #[test]
    fn owner_reads_the_validated_stream_once_and_rechecks_the_archived_peer_for_each_page() {
        use crate::{connection_history::History, stream_performance::Store};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("saved"));
        let history =
            History::open_with_reports(dir.path().join("history.json"), Some(store.clone()));
        let original = report(PAGE * 2 + 1);
        let id = original.id;
        let mut record = history.begin(&id.to_string(), "owner", "generated");
        history.connected(&mut record, false);
        let transfer = Transfer::new(history.clone());
        store.save("owner", &original).unwrap();
        assert!(
            transfer.page(id, 0).is_err(),
            "an active connection is never an archived report"
        );
        history.end(&mut record, true);
        assert_eq!(transfer.page(id, 0).unwrap().samples.len(), PAGE);
        let json = dir.path().join("saved").join(format!("{id}.json"));
        let paused = dir.path().join("held");
        std::fs::rename(&json, &paused).unwrap();
        assert_eq!(
            transfer.page(id, PAGE).unwrap().samples.len(),
            PAGE,
            "all pages belong to the verified snapshot"
        );
        assert_eq!(transfer.page(id, PAGE * 2).unwrap().samples.len(), 1);
        assert!(
            transfer.page(id, 0).is_err(),
            "finishing the download must drop the cache"
        );
        std::fs::rename(&paused, &json).unwrap();
        assert!(transfer.page(id, 0).is_ok());
        for _ in 0..crate::connection_history::LIMIT {
            history.begin(&Uuid::new_v4().to_string(), "other", "generated");
        }
        assert!(
            transfer.page(id, PAGE).is_err(),
            "the row must still be in this history"
        );
    }

    #[test]
    fn host_performance_service_queries_require_the_running_profile_and_are_local_only() {
        for query in [
            Request::HostReportIndex,
            Request::HostReport {
                id: Uuid::new_v4(),
                offset: 0,
            },
        ] {
            let json = serde_json::to_value(&query).unwrap();
            assert!(serde_json::from_value::<crate::host_admin::Request>(json).is_err());
            assert!(!query.is_mutation());
            assert!(query.clone().for_profile(Some("first")).is_err());
            let scoped = Request::Scoped {
                profile: "first".into(),
                request: Box::new(query),
            };
            assert!(scoped.clone().for_profile(Some("another")).is_err());
            assert!(scoped.for_profile(Some("first")).is_ok());
        }
    }
}

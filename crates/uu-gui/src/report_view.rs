//! Shared by local device history, foreground sharing, and the service UI.
//! Call on a worker only after the user explicitly asks to view a report.
use eframe::egui;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::{collections::VecDeque, sync::Arc};
use tempfile::TempDir;
use uu_core::stream_performance::Report;

pub(crate) fn background<T: Send + 'static>(
    ctx: &egui::Context,
    operation: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Receiver<anyhow::Result<T>> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(operation());
        ctx.request_repaint();
    });
    rx
}

pub(crate) fn receive<T>(rx: &Receiver<anyhow::Result<T>>) -> Option<anyhow::Result<T>> {
    match rx.try_recv() {
        Ok(reply) => Some(reply),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!(uu_i18n::text(
            "串流报告后台任务已停止"
        )))),
    }
}

fn document(report: &Report) -> anyhow::Result<(TempDir, url::Url)> {
    let dir = tempfile::Builder::new()
        .prefix("eclipse-stream-report-")
        .tempdir()?;
    let path = dir.path().join("report.html");
    std::fs::write(&path, uu_core::stream_performance::report::html(report))?;
    let url = url::Url::from_file_path(std::path::absolute(path)?)
        .map_err(|_| anyhow::anyhow!(uu_i18n::text("无法打开本地 HTML 报告")))?;
    Ok((dir, url))
}

pub(super) fn open_report(ctx: &egui::Context, report: &Report) -> anyhow::Result<()> {
    let (dir, url) = document(report)?;
    webbrowser::open(url.as_str())?;
    // Browsers may read the file after their launcher returns. Keep recent
    // previews until the UI closes, independently of the original JSON data.
    let expired = ctx.data_mut(|data| {
        let recent = data.get_temp_mut_or_default::<VecDeque<Arc<TempDir>>>(egui::Id::new(
            "opened-local-stream-reports",
        ));
        recent.push_back(Arc::new(dir));
        if recent.len() > 20 {
            recent.pop_front()
        } else {
            None
        }
    });
    drop(expired);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_report_is_created_only_for_viewing_and_readable_without_a_server() {
        let report = uu_core::stream_performance::Recording::new("Screen <test>".into(), 0)
            .finish(12_000, 12_000);
        let (dir, url) = document(&report).unwrap();
        assert_eq!(url.scheme(), "file");
        let file = url.to_file_path().unwrap();
        assert!(file.starts_with(dir.path()));
        let html = std::fs::read_to_string(&file).unwrap();
        assert!(html.contains("Screen &lt;test&gt;"));
        drop(dir);
        assert!(!file.exists());
    }
}

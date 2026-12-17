//! Launcher-owned storage draft and background preparation; Config stays frozen.
use super::storage_relocation::Prepared;
use eframe::egui;
use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
};

type Choice = Result<Option<PathBuf>, String>;
#[derive(Clone, Copy, Default)]
enum Folder {
    #[default]
    Data,
    State,
}

#[derive(Default)]
pub(super) struct Storage {
    source: Option<uu_core::Config>,
    data: String,
    state: String,
    picking: Folder,
    cancel: Option<mpsc::Sender<()>>,
    picker: Option<mpsc::Receiver<Choice>>,
    helper: Option<mpsc::Receiver<Result<Prepared, String>>>,
    notice: String,
    restarting: bool,
}
impl Storage {
    pub fn new(source: Option<&uu_core::Config>) -> Self {
        let mut value = Self {
            source: source.cloned(),
            ..Default::default()
        };
        value.discard();
        value
    }
    pub fn dirty(&self) -> bool {
        self.source.as_ref().is_some_and(|c| {
            Path::new(self.data.trim()) != c.data_dir || Path::new(self.state.trim()) != c.state_dir
        })
    }
    pub fn busy(&self) -> bool {
        self.picker.is_some() || self.helper.is_some() || self.restarting
    }
    pub fn saving_label(&self) -> &'static str {
        if self.dirty() {
            uu_i18n::text("迁移并重启")
        } else {
            uu_i18n::text("保存并应用")
        }
    }
    pub fn discard(&mut self) {
        if self.busy() {
            return;
        }
        if let Some(source) = &self.source {
            self.data = source.data_dir.display().to_string();
            self.state = source.state_dir.display().to_string();
        }
        self.notice.clear();
    }
    pub fn destination(&self) -> Result<Option<uu_core::Config>, String> {
        if !self.dirty() {
            return Ok(None);
        }
        let data_dir = PathBuf::from(self.data.trim());
        let state_dir = PathBuf::from(self.state.trim());
        if !data_dir.is_absolute() || !state_dir.is_absolute() {
            return Err(uu_i18n::text("配置目录必须是完整的绝对路径").into());
        }
        if data_dir.starts_with(&state_dir) || state_dir.starts_with(&data_dir) {
            return Err(uu_i18n::text("数据和状态目录必须分开，不能相同或嵌套").into());
        }
        Ok(Some(uu_core::Config {
            data_dir,
            state_dir,
            signaling_host: String::new(),
        }))
    }
    pub fn begin(&mut self, destination: uu_core::Config, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        let Some(source) = self.source.clone() else {
            self.notice = uu_i18n::text("无法确定当前配置，未开始迁移").into();
            return;
        };
        let (tx, rx) = mpsc::channel();
        let context = ctx.clone();
        let (cancel, cancelled) = mpsc::channel();
        match std::thread::Builder::new()
            .name("eclipse-profile-prepare".into())
            .spawn(move || {
                let result = prepare_when_idle(&source, &destination, cancelled)
                    .map_err(|e| format!("{e:#}"));
                let _ = tx.send(result);
                context.request_repaint();
            }) {
            Ok(_) => {
                self.helper = Some(rx);
                self.cancel = Some(cancel);
                self.notice = uu_i18n::text("正在检查目录，后台服务空闲后将迁移并重启。").into();
            }
            Err(error) => self.notice = error.to_string(),
        }
    }
    /// Only an explicit helper READY allows the launcher to bypass close-to-tray.
    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        if let Some(result) = self.picker.as_ref().and_then(receive) {
            self.picker = None;
            match result {
                Ok(Some(path)) => {
                    let field = match self.picking {
                        Folder::Data => &mut self.data,
                        Folder::State => &mut self.state,
                    };
                    *field = path.display().to_string();
                    self.notice.clear();
                }
                Ok(None) => {}
                Err(error) => self.notice = error,
            }
        }
        if let Some(result) = self.helper.as_ref().and_then(receive) {
            self.helper = None;
            self.cancel = None;
            match result {
                Ok(prepared) => {
                    prepared.release();
                    self.restarting = true;
                    return true;
                }
                Err(error) => {
                    self.notice = uu_i18n::format!("配置迁移未开始，当前目录保持不变：{error}")
                }
            }
        }
        if self.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        false
    }
    fn browse(&mut self, ctx: &egui::Context, folder: Folder) {
        if self.busy() {
            return;
        }
        let parent = eframe::viewport_window(ctx);
        self.picking = folder;
        let (title, draft) = match folder {
            Folder::Data => (uu_i18n::text("数据目录 · data"), &self.data),
            Folder::State => (uu_i18n::text("状态目录 · state"), &self.state),
        };
        let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(window) = &parent {
            dialog = dialog.set_parent(window.as_ref());
        }
        if !draft.is_empty() {
            dialog = dialog.set_directory(draft);
        }
        let (tx, rx) = mpsc::channel();
        let context = ctx.clone();
        match std::thread::Builder::new()
            .name("eclipse-profile-folder".into())
            .spawn(move || {
                let _parent = parent;
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map(|runtime| {
                        runtime
                            .block_on(dialog.pick_folder())
                            .map(|file| file.path().to_owned())
                    })
                    .map_err(|error| error.to_string());
                let _ = tx.send(result);
                context.request_repaint();
            }) {
            Ok(_) => self.picker = Some(rx),
            Err(error) => self.notice = error.to_string(),
        }
    }
    pub fn show(&mut self, ui: &mut egui::Ui) {
        use super::theme;
        ui.horizontal_wrapped(|ui| {
            theme::section_title(ui, uu_i18n::text("配置存储"));
            if let Some(source) = &self.source {
                if ui
                    .add_enabled(
                        !self.busy(),
                        theme::ghost_button(uu_i18n::text("打开配置目录")).small(),
                    )
                    .clicked()
                {
                    self.notice = open_directory(&source.data_dir)
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_default();
                }
            }
        });
        let Some(source) = self.source.clone() else {
            ui.label(uu_i18n::text("当前配置不可用"));
            return;
        };
        ui.spacing_mut().item_spacing.y = 5.;
        for (folder, title, description, live) in [
            (
                Folder::Data,
                uu_i18n::text("数据目录 · data"),
                uu_i18n::text("设置、设备、配对与插件"),
                &source.data_dir,
            ),
            (
                Folder::State,
                uu_i18n::text("状态目录 · state"),
                uu_i18n::text("日志、缓存和运行记录"),
                &source.state_dir,
            ),
        ] {
            ui.push_id(title, |ui| {
                let mut editor = |ui: &mut egui::Ui| {
                    ui.add_enabled_ui(!self.busy(), |ui| {
                        let value = match folder {
                            Folder::Data => &mut self.data,
                            Folder::State => &mut self.state,
                        };
                        let browse = theme::field_with_action(
                            ui,
                            uu_i18n::text("浏览…"),
                            true,
                            |ui, width| {
                                if ui
                                    .add(theme::Input::new(value).desired_width(width))
                                    .changed()
                                {
                                    self.notice.clear();
                                }
                            },
                        );
                        if Path::new(value.trim()) != live {
                            ui.weak(uu_i18n::format!("当前：{}", live.display()));
                        }
                        if browse.clicked() {
                            self.browse(ui.ctx(), folder);
                        }
                    });
                };
                if ui.available_width() >= 450. {
                    ui.horizontal(|ui| {
                        let detail = ui.available_width() >= 635.;
                        let width = if detail { 174. } else { 116. };
                        ui.allocate_ui_with_layout(
                            egui::vec2(width, 36.),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(width);
                                ui.spacing_mut().item_spacing.y = 2.;
                                if !detail {
                                    ui.add_space(7.);
                                }
                                ui.strong(title).on_hover_text(description);
                                if detail {
                                    ui.small(description);
                                }
                            },
                        );
                        ui.vertical(&mut editor);
                    });
                } else {
                    ui.strong(title).on_hover_text(description);
                    editor(ui);
                }
            });
            ui.add_space(4.);
        }
        if self.dirty() && self.notice.is_empty() {
            ui.label(
                egui::RichText::new(uu_i18n::text(
                    "只复制更改的目录，请选择空目录。迁移后保留原文件。",
                ))
                .color(theme::palette(ui.visuals()).muted),
            );
        }
        if !self.notice.is_empty() {
            ui.label(&self.notice);
        }
        if self.cancel.is_some()
            && ui
                .add(theme::ghost_button(uu_i18n::text("取消迁移")))
                .clicked()
        {
            self.cancel_wait();
        }
    }

    fn cancel_wait(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        // A prepared assistant is still guarded. Dropping the receiver cancels
        // even a READY result that raced this click, without exiting the app.
        self.helper = None;
        self.notice.clear();
    }
}

fn prepare_when_idle(
    source: &uu_core::Config,
    target: &uu_core::Config,
    cancelled: mpsc::Receiver<()>,
) -> anyhow::Result<Prepared> {
    #[cfg(windows)]
    if source.data_dir != target.data_dir {
        use uu_core::service_admin::windows::build_status;
        let owner = uu_core::service_profile::directory_key(&source.data_dir)?;
        while build_status().is_ok_and(|b| b.profile.as_deref() == Some(&owner))
            && !crate::service_ui::enrollment_restart_ready()?
        {
            if !matches!(
                cancelled.recv_timeout(std::time::Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                anyhow::bail!("迁移已取消");
            }
        }
    }
    if !matches!(cancelled.try_recv(), Err(mpsc::TryRecvError::Empty)) {
        anyhow::bail!("迁移已取消");
    }
    super::storage_relocation::prepare(source, target)
}

fn receive<T>(rx: &mpsc::Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(value) => Some(value),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => {
            Some(Err(uu_i18n::text("配置目录后台任务已停止，请重试").into()))
        }
    }
}
pub(crate) fn open_directory(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(windows)]
    let mut command = Command::new("explorer.exe");
    #[cfg(not(windows))]
    let mut command = Command::new("xdg-open");
    command.arg(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command.spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> uu_core::Config {
        let root = std::env::temp_dir().join("eclipse-storage-ui-current");
        uu_core::Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: String::new(),
        }
    }
    #[test]
    fn data_and_state_are_independent_and_cancelling_does_not_switch_the_live_profile() {
        let live = config();
        let mut ui = Storage::new(Some(&live));
        assert!(!ui.dirty());
        ui.data = std::env::temp_dir().join("new-data").display().to_string();
        let new = ui.destination().unwrap().unwrap();
        assert_eq!(new.state_dir, live.state_dir);
        assert_ne!(new.data_dir, live.data_dir);
        ui.discard();
        ui.state = std::env::temp_dir().join("new-state").display().to_string();
        let new = ui.destination().unwrap().unwrap();
        assert_eq!(new.data_dir, live.data_dir);
        assert_ne!(new.state_dir, live.state_dir);
        ui.data = ui.state.clone();
        assert!(ui.destination().is_err());
        ui.data = "relative-data".into();
        assert!(ui.destination().is_err());
        ui.discard();
        assert!(!ui.dirty());
        assert_eq!(ui.saving_label(), uu_i18n::text("保存并应用"));
    }

    #[test]
    fn cancelling_the_wait_cannot_publish_a_late_helper_or_close_the_window() {
        let mut state = Storage::new(Some(&config()));
        let (tx, rx) = mpsc::channel();
        let (cancel, cancelled) = mpsc::channel();
        state.cancel = Some(cancel);
        state.helper = Some(rx);
        state.cancel_wait();
        assert!(cancelled.try_recv().is_ok());
        assert!(tx.send(Err("late".into())).is_err());
        assert!(!state.poll(&egui::Context::default()));
        assert!(!state.busy());
    }
}

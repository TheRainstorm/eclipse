//! Shared rendering for the service page and the floating host session center.
use eframe::egui;
#[cfg(test)]
use uu_core::host_admin::SessionCenter;
/// Deferred action from the shared session-center UI. Native dialogs must run
/// on a worker thread, then the host submits the selected paths as one bounded
/// local manager request.
#[derive(Debug)]
pub(crate) enum Action {
    Request(uu_core::host_admin::Request),
    ChooseFiles { session: String },
    ChooseFolder { session: String },
}

enum Target {
    Local(String),
    Requested(uuid::Uuid),
}

#[derive(Default)]
pub(crate) struct FilePushPicker {
    job: Option<(Target, std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>)>,
}

impl FilePushPicker {
    pub(crate) fn request(&mut self, session: String, folder: bool, ctx: &egui::Context) {
        let title = uu_i18n::text(if folder {
            "选择要发送到控制端的文件夹"
        } else {
            "选择要发送到控制端的文件"
        });
        self.start(Target::Local(session), folder, title.into(), ctx);
    }

    pub(crate) fn requested(&mut self, request: uu_core::host_admin::center::Picker, ctx: &egui::Context) {
        let recipient: String = request.recipient.chars().filter(|c| !c.is_control()).take(64).collect();
        let title = if request.folder {
            uu_i18n::format!("选择要发送给「{recipient}」的文件夹")
        } else {
            uu_i18n::format!("选择要发送给「{recipient}」的文件")
        };
        self.start(Target::Requested(request.id), request.folder, title, ctx);
    }

    pub(crate) fn busy(&self) -> bool { self.job.is_some() }

    fn start(&mut self, target: Target, folder: bool, title: String, ctx: &egui::Context) {
        if self.busy() { return; }
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let dialog = rfd::FileDialog::new().set_title(title);
            let paths = if folder {
                dialog.pick_folder().map(|path| vec![path])
            } else {
                dialog.pick_files()
            };
            let _ = tx.send(paths.unwrap_or_default());
            repaint.request_repaint();
        });
        self.job = Some((target, rx));
    }

    pub(crate) fn poll(&mut self) -> Option<uu_core::host_admin::Request> {
        let (_, rx) = self.job.as_ref()?;
        let paths = match rx.try_recv() {
            Ok(paths) => paths,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Vec::new(),
        };
        match self.job.take()?.0 {
            Target::Local(_) if paths.is_empty() => None,
            Target::Local(session) => Some(uu_core::host_admin::Request::SessionPushFiles { session, paths }),
            Target::Requested(id) => Some(uu_core::host_admin::Request::PickedFiles { id, paths }),
        }
    }
}

mod stream;
pub(super) use stream::Stream;
mod floating;
#[cfg(test)]
pub(super) use floating::ball;
pub(super) use floating::{Floating, Summary};

mod panel;
pub(super) use panel::{device_count, show};

#[cfg(test)]
pub(super) fn fixture() -> SessionCenter {
    use uu_core::{
        device_trust::{InputPermissions, Permissions},
        host_admin::SessionControl,
        shared_host::SessionControlSnapshot,
    };
    let screen = uu_core::screen_control::RemoteScreen {
        id: 0,
        refresh_hz: 120,
        kind: 0,
        width: 1920,
        height: 1080,
        dpi_scale: None,
        video_track_index: 0,
        display_name: r"\\.\DISPLAY1".into(),
        primary: true,
    };
    SessionCenter {
        picker: None,
        desktop: None,
        input: uu_core::host_input::Snapshot {
            policy: uu_core::host_input::Policy {
                game_room: true,
                ..Default::default()
            },
            keyboard_mouse_paused: false,
            manually_paused: false,
            local_activity_supported: true,
        },
        sessions: [
            ("demo-a1", "controller-a", "Studio", 0, true),
            ("demo-a2", "controller-a", "Studio", 1, false),
            ("demo-b1", "controller-b", "Travel", 0, false),
        ]
        .into_iter()
        .map(|(id, peer, name, selected, pad)| SessionControl {
            id: id.into(),
            peer: peer.into(),
            name: name.into(),
            status: if selected == 0 {
                "1920×1080 · 60 FPS"
            } else {
                "2560×1440 · 120 FPS"
            }
            .into(),
            permissions: Permissions::CONTROL,
            control: Some(SessionControlSnapshot {
                input: if pad {
                    InputPermissions::ALL
                } else {
                    InputPermissions::NONE
                },
                max_input: InputPermissions::ALL,
                fps: if selected == 0 { 60 } else { 120 },
                bitrate_kbps: 18000,
                display: Some(selected),
                displays: vec![
                    screen.clone(),
                    uu_core::screen_control::RemoteScreen {
                        id: 1,
                        primary: false,
                        display_name: r"\\.\DISPLAY2".into(),
                        width: 2560,
                        height: 1440,
                        ..screen.clone()
                    },
                ],
                keyboard_mouse_active: pad,
                collaboration: pad.then_some(uu_core::host_input::Collaboration::On),
                gamepads: usize::from(pad),
                gamepad_error: None,
                quality_error: None,
                file_transfer_available: true,
            }),
        })
        .collect(),
    }
}

impl crate::App {
    pub(super) fn show_stream_center(&mut self, ctx: &egui::Context, toggle: bool) {
        if !self.active_session || self.stream_target.is_none() || self.controller.is_none()
            || self.controller.closing() || !ctx.input(|input| input.focused) {
            return;
        }
        self.release_pointer_capture(ctx);
        self.stream_menu.open = false;
        self.displays.menu_open = false;
        ctx.memory_mut(|m| m.close_popup());
        if toggle { self.stream_center.toggle(); } else { self.stream_center.open(); }
        self.update_keyboard_capture(ctx);
        ctx.request_repaint();
    }

    pub(super) fn host_session_window(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.workspace.host_sessions_requested) {
            self.host_sessions.open();
        }
        if self.stream_target.is_some() || self.workspace_tabs.is_some() {
            return;
        }
        #[cfg(windows)]
        let summary = self
            .workspace
            .background_service
            .session_summary(&self.workspace.host);
        #[cfg(not(windows))]
        let summary = self.workspace.host.session_summary();
        self.host_sessions.show(ctx, summary, |ui| {
            #[cfg(windows)]
            self.workspace
                .background_service
                .session_center(ui, &mut self.workspace.host);
            #[cfg(not(windows))]
            self.workspace.host.session_center(ui);
        });
    }

    pub(super) fn host_chat_window(&mut self, ctx: &egui::Context) {
        if std::mem::take(&mut self.workspace.host_chat_requested) {
            self.host_chat.open();
        }
        if self.stream_target.is_some() || self.workspace_tabs.is_some() {
            return;
        }
        #[cfg(windows)]
        let (messages, latest_client_id, targets, error) = self
            .workspace
            .background_service
            .host_chat_snapshot(&self.workspace.host);
        #[cfg(not(windows))]
        let (messages, latest_client_id, targets, error) = self.workspace.host.chat_snapshot();

        let action = self
            .host_chat
            .show(ctx, messages, latest_client_id, targets, error);
        if let Some(action) = action {
            match action {
                crate::chat_ui::HostChatAction::Send { session, text } => {
                    #[cfg(windows)]
                    let result = self.workspace.background_service.send_host_chat(
                        &self.workspace.host,
                        session,
                        text,
                    );
                    #[cfg(not(windows))]
                    let result = self.workspace.host.send_chat(session, text);
                    self.host_chat.set_error(result.err());
                }
                crate::chat_ui::HostChatAction::Clear => {
                    #[cfg(windows)]
                    self.workspace
                        .background_service
                        .clear_host_chat(&self.workspace.host);
                    #[cfg(not(windows))]
                    self.workspace.host.clear_chat();
                    self.host_chat.set_error(None);
                }
            }
        }
    }
}

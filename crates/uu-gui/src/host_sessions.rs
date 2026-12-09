//! Shared rendering for the service page and the floating host session center.
use eframe::egui;
#[cfg(test)]
use uu_core::host_admin::SessionCenter;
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
                gamepads: usize::from(pad),
                gamepad_error: None,
                quality_error: None,
            }),
        })
        .collect(),
    }
}

impl crate::App {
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
}

//! Render the real widgets against generated state on a launcher-owned X server.
use super::*;
use crate::workspace_ui::{Page, SettingsView};
use std::path::PathBuf;

#[derive(serde::Serialize)]
struct Label {
    text: String,
    bounds: [i32; 4],
    elided: bool,
    clipped: bool,
}

impl Label {
    fn center(&self) -> Pos2 {
        let [left, top, right, bottom] = self.bounds;
        egui::pos2((left + right) as f32 * 0.5, (top + bottom) as f32 * 0.5)
    }
}

// Read the final paint lists, including popup layers. Only generated windows
// call this function. Keep layout truncation separate from scroll clipping.
fn labels(ctx: &egui::Context) -> Vec<Label> {
    fn collect(shape: &egui::Shape, clip: Rect, labels: &mut Vec<Label>) {
        match shape {
            egui::Shape::Text(text) if !text.galley.text().trim().is_empty() => {
                let bounds = text.galley.rect.translate(text.pos.to_vec2());
                if clip.intersects(bounds) && text.opacity_factor > 0. {
                    labels.push(Label {
                        text: text.galley.text().to_owned(),
                        bounds: [bounds.left(), bounds.top(), bounds.right(), bounds.bottom()]
                            .map(|v| v.round() as i32),
                        elided: text.galley.elided,
                        clipped: !clip.expand(1.).contains_rect(bounds),
                    });
                }
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    collect(shape, clip, labels);
                }
            }
            _ => {}
        }
    }
    let mut labels = Vec::new();
    let screen = ctx.screen_rect();
    let layers = ctx.memory(|memory| memory.layer_ids().collect::<Vec<_>>());
    ctx.graphics(|graphics| {
        for layer in layers {
            if let Some(list) = graphics.get(layer) {
                for entry in list.all_entries() {
                    collect(&entry.shape, screen.intersect(entry.clip_rect), &mut labels);
                }
            }
        }
    });
    labels
}

fn long_names() -> bool {
    std::env::var("ECLIPSE_UI_PREVIEW_LONG_NAMES").as_deref() == Ok("1")
}

fn generated_center() -> uu_core::host_admin::SessionCenter {
    let mut center = crate::host_sessions::fixture();
    if long_names() {
        for session in &mut center.sessions {
            session
                .name
                .push_str(" · Studio workstation 2026 — 多显示器工作站");
        }
    }
    center
}

fn transfer_fixture(ctx: &egui::Context) {
    use uu_core::file_transfer::{
        Client, TransferDirection, TransferSnapshot, TransferStatus, TransportMode,
    };
    let client = Client::new();
    let saved = "海岛旅行相册.zip";
    let status = [
        TransferStatus::Failed {
            reason: "目标目录空间不足".into(),
        },
        TransferStatus::Completed {
            saved_path: format!("Downloads/{saved}"),
        },
        TransferStatus::Transferring,
        TransferStatus::Completed { saved_path: "Downloads/插图 (1).png".into() },
    ];
    let names = [
        "设计草图.pdf",
        saved,
        if long_names() {
            "新版本演示视频_工作区与串流界面操作演示_高分辨率版_第一段.mp4"
        } else {
            "演示视频.mp4"
        },
        "插图.png",
    ];
    let rows = status
        .into_iter()
        .enumerate()
        .map(|(i, status)| TransferSnapshot {
            transfer_id: i as u64 + 1,
            direction: if i >= 2 {
                TransferDirection::Upload
            } else {
                TransferDirection::Download
            },
            file_name: names[i].into(),
            local_path: PathBuf::new(),
            total_bytes: 256 << 20,
            transferred_bytes: if i == 2 { 96 << 20 } else { 256 << 20 },
            speed_bytes_per_sec: (20 << 20) as f64,
            eta_secs: (i == 2).then_some(8.),
            mode: TransportMode::DataChannel,
            status,
        })
        .collect::<Vec<_>>();
    crate::transfer_ui::hud::transfer_panel(ctx, &client, &rows);
}

pub(super) fn run() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    super::owned_display::check(&std::env::var("DISPLAY").unwrap()).unwrap();
    let output = PathBuf::from(
        std::env::var_os("ECLIPSE_MENU_PREVIEW").expect("explicit screenshot destination"),
    );
    assert!(!output.exists());
    let surface = std::env::var("ECLIPSE_UI_PREVIEW_SURFACE").unwrap_or_else(|_| "menus".into());
    let color = match std::env::var("ECLIPSE_UI_PREVIEW_THEME")
        .as_deref()
        .unwrap_or("blue")
    {
        "blue" => crate::theme::ColorTheme::Blue,
        "light_blue" => crate::theme::ColorTheme::LightBlue,
        "animal" => crate::theme::ColorTheme::Animal,
        "sky_blue" => crate::theme::ColorTheme::SkyBlue,
        _ => panic!("explicit supported preview theme required"),
    };
    assert!(matches!(
        surface.as_str(),
        "empty"
            | "devices"
            | "wallpaper"
            | "device-menu"
            | "settings"
            | "appearance"
            | "shortcuts"
            | "host-send"
            | "menus"
            | "device-config"
            | "device-details"
            | "virtual-displays"
            | "transfers"
            | "connections"
            | "service-management" | "service-degraded" | "assistance-menu"
            | "assistance-request"
            | "assistance-notice"
            | "add-server" | "edit-server" | "account-login" | "account-network"
            | "add-device" | "tailscale"
            | "host-sessions"
            | "host-ball"
            | "host-floating"
            | "stream-center" | "stream-ball" | "control-center"
    ));
    struct Preview {
        app: crate::App,
        virtual_displays: crate::virtual_display_ui::State,
        output: PathBuf,
        surface: String,
        frames: u32,
        click: Option<(Pos2, egui::PointerButton)>,
        saved: Arc<AtomicBool>,
        started: std::time::Instant,
    }
    impl eframe::App for Preview {
        fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
            [0.; 4]
        }
        fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
            if std::env::var_os("ECLIPSE_UI_PREVIEW_LAYOUT").is_none() {
                return; // Interactive smoke tests drive their own pointer on Xvfb.
            }
            // Advance egui's animation clock independently of the software renderer.
            input.time = Some(f64::from(self.frames) / 20.);
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. }
                )
            });
            if let Some((pos, button)) = self.click {
                input.events.push(egui::Event::PointerMoved(pos));
                if matches!(self.frames, 3 | 4) {
                    input.events.push(egui::Event::PointerButton {
                        pos,
                        button,
                        pressed: self.frames == 3,
                        modifiers: Default::default(),
                    });
                }
            } else {
                input.events.push(egui::Event::PointerGone);
            }
        }
        fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
            if let Some(image) = ctx.input(|i| {
                i.events.iter().find_map(|e| {
                    if let egui::Event::Screenshot { image, .. } = e {
                        Some(image.clone())
                    } else {
                        None
                    }
                })
            }) {
                let data: Vec<_> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
                image::save_buffer(
                    &self.output,
                    &data,
                    image.size[0] as u32,
                    image.size[1] as u32,
                    image::ColorType::Rgba8,
                )
                .unwrap();
                self.saved.store(true, Ordering::Release);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if !matches!(
                self.surface.as_str(),
                "host-sessions" | "host-send" | "host-ball" | "host-floating" | "transfers"
                | "stream-center" | "stream-ball" | "control-center"
            ) {
                if self.surface == "wallpaper" {
                    self.app.background.paint_background(ctx, ctx.screen_rect());
                }
                self.app.preview_title_bar(ctx);
            }
            if matches!(
                self.surface.as_str(),
                "settings" | "appearance" | "shortcuts"
            ) {
                self.app.settings_home(ctx);
            } else if matches!(
                self.surface.as_str(),
                "devices"
                    | "wallpaper"
                    | "device-menu"
                    | "empty"
                    | "device-config"
                    | "device-details"
                    | "connections"
                    | "service-management" | "service-degraded" | "assistance-menu"
                    | "assistance-request"
                    | "assistance-notice"
                    | "add-server" | "edit-server" | "account-login" | "account-network"
                    | "add-device" | "tailscale"
            ) {
                self.app.workspace_home(ctx);
                self.app.workspace_dialogs(ctx);
            } else if self.surface == "control-center" {
                // Realistic desktop stream backdrop behind the floating control center
                egui::CentralPanel::default()
                    .frame(egui::Frame::none().fill(egui::Color32::from_rgb(20, 32, 50)))
                    .show(ctx, |ui| {
                        let rect = ui.max_rect();
                        ui.painter().rect_filled(
                            Rect::from_min_max(rect.left_top(), egui::pos2(rect.right(), rect.center().y)),
                            0.0,
                            egui::Color32::from_rgb(24, 42, 68),
                        );
                        ui.painter().text(
                            rect.left_top() + egui::vec2(24.0, 24.0),
                            egui::Align2::LEFT_TOP,
                            "Eclipse · 串流画面预览背景",
                            egui::FontId::proportional(15.0),
                            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 130),
                        );
                    });
                self.app.stream_menu.open = true;
                self.app.stream_menu.anchor = egui::pos2(440.0, 18.0);
                let _ = self.app.stream_controls(ctx);
            } else if matches!(self.surface.as_str(), "stream-center" | "stream-ball") {
                self.app.stream_center.preview(ctx, self.surface == "stream-center");
                egui::CentralPanel::default().frame(egui::Frame::none().fill(egui::Color32::from_rgb(28, 47, 70)))
                    .show(ctx, |ui| {
                        let rect=ui.max_rect();
                        ui.painter().text(rect.left_top()+egui::vec2(20.,20.), egui::Align2::LEFT_TOP,
                            "Eclipse · 串流窗口", egui::FontId::proportional(16.), egui::Color32::WHITE);
                    });
            } else if self.surface == "host-floating" {
                if self.frames == 0 {
                    self.app.host_sessions.open();
                }
                let center = crate::host_sessions::fixture();
                self.app.host_sessions.show(
                    ctx,
                    crate::host_sessions::Summary::from(&center),
                    |ui| {
                        let _ = crate::host_sessions::show(ui, &center);
                    },
                );
            } else if self.surface == "host-ball" {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        let _ = crate::host_sessions::ball(
                            ui,
                            crate::host_sessions::Summary {
                                devices: 2,
                                paused: false,
                            },
                        );
                    });
            } else if matches!(self.surface.as_str(), "host-sessions" | "host-send") {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(crate::theme::palette(&ctx.style().visuals).base)
                            .inner_margin(12.),
                    )
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            let _ = crate::host_sessions::show(ui, &generated_center());
                        });
                    });
            } else if self.surface == "transfers" {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none().fill(crate::theme::palette(&ctx.style().visuals).base),
                    )
                    .show(ctx, |_| {});
                transfer_fixture(ctx);
            } else if self.surface == "virtual-displays" {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(crate::theme::palette(&ctx.style().visuals).base)
                            .inner_margin(24.),
                    )
                    .show(ctx, |ui| {
                        self.virtual_displays.show_generated_preview(ui);
                    });
            } else {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(crate::theme::palette(&ctx.style().visuals).base)
                            .inner_margin(24.),
                    )
                    .show(ctx, |ui| {
                        ui.heading("Eclipse · 生成业务菜单预览");
                        ui.add_space(18.);
                        ui.columns(3, |columns| {
                            for (index, title) in ["画面", "编码", "声音"].into_iter().enumerate()
                            {
                                popup_frame(&mut columns[index]).show(&mut columns[index], |ui| {
                                    ui.set_width(MENU_WIDTH);
                                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                                    menu_heading(ui, title, "");
                                    separator(ui);
                                    match index {
                                        0 => self.app.picture_menu(ui),
                                        1 => self.app.encoding_menu(ui),
                                        _ => self.app.audio_menu(ui),
                                    }
                                });
                            }
                        });
                    });
            }
            self.frames += 1;
            if self.frames == 3 && self.surface == "assistance-menu" {
                let rect = ctx.data(|d| d.get_temp::<egui::Rect>(egui::Id::new("assist-rotation")))
                    .expect("generated assistance has a refresh menu");
                self.click = Some((rect.center(), egui::PointerButton::Primary));
            }
            if self.frames == 3 && matches!(self.surface.as_str(), "device-menu" | "host-send") {
                let clients = generated_center();
                let (label, button) = if self.surface == "host-send" {
                    (clients.sessions[0].name.as_str(), egui::PointerButton::Secondary)
                } else {
                    (
                        self.app.workspace.book.devices[0].name.as_str(),
                        egui::PointerButton::Secondary,
                    )
                };
                let target = labels(ctx)
                    .into_iter()
                    .find(|item| item.text == label)
                    .expect("preview action must be visible");
                self.click = Some((target.center(), button));
            }
            let capture = if self.surface == "host-floating" {
                self.started.elapsed().as_secs() >= 5
            } else {
                self.frames == 10
            };
            if capture {
                if let Some(path) = std::env::var_os("ECLIPSE_UI_PREVIEW_LAYOUT") {
                    let labels = labels(ctx);
                    assert!(!labels.is_empty());
                    let expected = match self.surface.as_str() {
                        "device-menu" => Some("设备详情…"),
                        "host-send" => Some("发送文件夹…"),
                        "assistance-menu" => Some("更新频率"),
                        _ => None,
                    };
                    if let Some(label) = expected {
                        assert!(
                            labels.iter().any(|item| item.text == uu_i18n::text(label)),
                            "preview menu did not open"
                        );
                    }
                    let layout = serde_json::json!({
                        "generated": true, "surface": self.surface,
                        "width": ctx.screen_rect().width(), "height": ctx.screen_rect().height(),
                        "language": uu_i18n::language(), "labels": labels,
                    });
                    std::fs::write(path, serde_json::to_vec(&layout).unwrap()).unwrap();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
            }
            ctx.request_repaint();
        }
    }
    let saved = Arc::new(AtomicBool::new(false));
    let check = saved.clone();
    let width = std::env::var("ECLIPSE_UI_PREVIEW_WIDTH")
        .ok()
        .map(|value| value.parse::<u32>().unwrap())
        .unwrap_or(1100);
    assert!(if surface == "host-ball" {
        width == 64
    } else if matches!(
        surface.as_str(),
        "host-sessions" | "host-send" | "host-floating"
    ) {
        (360..=600).contains(&width)
    } else {
        (560..=1240).contains(&width)
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_transparent(surface == "host-ball")
            .with_inner_size([
                width as f32,
                if surface == "host-ball" {
                    64.
                } else if matches!(surface.as_str(), "host-sessions" | "host-send") {
                    600.
                } else {
                    800.
                },
            ]),
        vsync: false,
        event_loop_builder: Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            builder.with_any_thread(true);
        })),
        ..Default::default()
    };
    eframe::run_native(
        "Generated application UI",
        options,
        Box::new(move |cc| {
            let mut app = crate::App::new(cc, None, None, false, None);
            app.preferences.wallpaper_enabled = surface == "appearance";
            app.preferences.lan_discovery = false;
            app.preferences.color_theme = color;
            if std::env::var("ECLIPSE_UI_PREVIEW_LANGUAGE").as_deref() == Ok("en") {
                app.preferences.language = uu_i18n::Language::English;
                uu_i18n::set_language(app.preferences.language);
            }
            let mode = if std::env::var("ECLIPSE_UI_PREVIEW_DARK").as_deref() == Ok("1") {
                egui::ThemePreference::Dark
            } else {
                egui::ThemePreference::Light
            };
            app.preferences.theme_preference = mode;
            crate::theme::apply_appearance(&cc.egui_ctx, mode, color);
            cc.egui_ctx
                .style_mut(|style| style.interaction.tooltip_delay = 60.);
            if surface == "wallpaper" {
                app.preferences.wallpaper_enabled = true;
                app.background.generated_wallpaper(&cc.egui_ctx);
            }
            let mut profile = uu_core::device_book::Profile::new(
                "生成工作站",
                uu_core::device_book::Destination::Ip {
                    address: "preview.example.invalid:48998".into(),
                    legacy_device: None,
                },
            );
            let mut preview_settings = uu_core::client_settings::ClientSettings {
                fps: 120,
                resolution: 3,
                bitrate: 4,
                custom_mbps: 79,
                ..Default::default()
            };
            match std::env::var("ECLIPSE_UI_PREVIEW_VIDEO_CHOICE").as_deref() {
                Ok("other") => {
                    preview_settings.follow_remote_fps = false;
                    preview_settings.fps = 144;
                    preview_settings.resolution = uu_core::client_settings::CUSTOM_RESOLUTION;
                    preview_settings.custom_resolution = [1280, 720];
                }
                Ok("custom") => {
                    preview_settings.follow_remote_fps = false;
                    preview_settings.fps = 177;
                    preview_settings.resolution = uu_core::client_settings::CUSTOM_RESOLUTION;
                    preview_settings.custom_resolution = [3458, 1450];
                }
                _ => {}
            }
            let config =
                uu_core::client_settings::NamedClientSettings::new("桌面 4K", preview_settings);
            profile.selected_client = Some(config.id.clone());
            profile.client_configs.push(config);
            app.workspace.book.devices = vec![profile.clone()];
            if matches!(
                surface.as_str(),
                "connections" | "add-server" | "edit-server" | "account-login" | "account-network" | "add-device" | "tailscale"
                    | "service-management" | "service-degraded" | "assistance-menu" | "assistance-request" | "assistance-notice"
            ) {
                app.workspace.open_generated_connection_preview(&surface);
            } else if matches!(surface.as_str(), "settings" | "appearance" | "shortcuts") {
                use crate::settings_page::SoftwareSection;
                app.select_workspace_page(Page::Settings);
                app.workspace.route.settings = SettingsView::Software(match surface.as_str() {
                    "appearance" => SoftwareSection::Appearance,
                    "shortcuts" => SoftwareSection::Shortcuts,
                    _ => SoftwareSection::General,
                });
            } else if surface == "empty" {
                app.workspace.book.devices.clear();
            } else if matches!(
                surface.as_str(),
                "device-details" | "devices" | "device-menu" | "wallpaper"
            ) {
                app.workspace
                    .open_generated_device_details(&cc.egui_ctx, &profile);
                if long_names() {
                    app.workspace.book.devices[0].name =
                        "Studio workstation 2026 — 主工作站与副显示器 · 远程设计环境".into();
                }
                if surface != "device-details" {
                    use crate::device_presence::Status;
                    use uu_core::device_book::Destination;
                    app.workspace.route.device = crate::workspace_ui::DeviceView::List;
                    app.workspace.generated_status(0, Status::Online);
                    for (index, name) in ["Studio", "旅行笔记本", "客厅电脑", "Linux · Dev"]
                        .into_iter()
                        .enumerate()
                    {
                        let service = app.workspace.book.services[0].id.clone();
                        let destination = match index {
                            1 => Destination::Vps {
                                service,
                                device: "generated".into(),
                            },
                            2 => Destination::Assistance {
                                service,
                                device: "001002003".into(),
                            },
                            _ => Destination::Ip {
                                address: format!("192.0.2.{}:48998", index + 10),
                                legacy_device: None,
                            },
                        };
                        let mut device = uu_core::device_book::Profile::new(name, destination);
                        device.id = format!("generated-{index}");
                        app.workspace.book.devices.push(device);
                        if index == 1 {
                            app.workspace.generated_status(index + 1, Status::Offline);
                        }
                    }
                }
            } else if surface == "device-config" {
                app.workspace.open_generated_preview_editor(&profile);
            } else {
                app.stream_target = Some(crate::sessions::StreamTarget {
                    connection: crate::sessions::ConnectionTarget::NativeInvitation(
                        "generated-unused-invitation".into(),
                    ),
                    alias: "Generated preview".into(),
                    view_only: true,
                });
                app.preferences.codec = crate::settings::CodecPreference::Auto;
                app.preferences.hdr = true;
                app.target_fps = 165;
                let stats = Arc::new(uu_core::media::MediaStats::default());
                *stats.codec.lock().unwrap() = "video/HEVC".into();
                stats.width.store(2560, Ordering::Relaxed);
                stats.height.store(1440, Ordering::Relaxed);
                stats.rtt_ms.store(9, Ordering::Relaxed);
                stats.control_open.store(1, Ordering::Release);
                stats.audio.volume.store(72, Ordering::Relaxed);
                *stats.audio.status.lock().unwrap() = "Opus".into();
                app.fps.insert(app.selected_track, 120.0);
                if surface == "control-center" {
                    app.onboarding_open = false;
                    if let Some(target) = app.stream_target.as_mut() {
                        target.alias = "Studio 4090 工作站".into();
                        target.view_only = false;
                    }
                    app.view_only = false;
                    app.hud = true;
                    app.displays.selected = Some(1);
                    stats.chat.receive_from_host(1, "远程协助已连通，帮我看下网络设置".into(), 0);
                    *stats.remote_screens.lock().unwrap() = uu_core::screen_control::RemoteScreens {
                        current_id: 1,
                        screens: vec![
                            uu_core::screen_control::RemoteScreen {
                                id: 1,
                                refresh_hz: 165,
                                kind: 0,
                                width: 2560,
                                height: 1440,
                                dpi_scale: Some(125),
                                video_track_index: 0,
                                display_name: r"\\.\DISPLAY1".into(),
                                primary: true,
                            },
                            uu_core::screen_control::RemoteScreen {
                                id: 2,
                                refresh_hz: 60,
                                kind: 1,
                                width: 1920,
                                height: 1080,
                                dpi_scale: Some(100),
                                video_track_index: -1,
                                display_name: r"\\.\DISPLAY2".into(),
                                primary: false,
                            },
                        ],
                    };
                    app.stream_menu.active_tab = match std::env::var("ECLIPSE_UI_PREVIEW_CC_TAB").as_deref() {
                        Ok("input") => MenuTab::Input,
                        Ok("security") => MenuTab::Security,
                        Ok("tools") => MenuTab::Tools,
                        _ => MenuTab::Picture,
                    };
                    if std::env::var("ECLIPSE_UI_PREVIEW_CC_ENHANCE").as_deref() == Ok("1") {
                        app.stream_menu.enhance_open = true;
                        app.preferences.video_enhance.super_resolution.placement =
                            uu_core::video_enhance::EnhancePlacement::Client;
                    }
                }
                app.controller =
                    crate::connection::Controller::new(uu_core::controller::ControllerHandle {
                        stopped: Arc::new(AtomicBool::new(true)),
                        events: std::sync::mpsc::channel().1,
                        frames: uu_core::media::frame_channel().1,
                        input: tokio::sync::mpsc::unbounded_channel().0,
                        native_input: None,
                        settings: tokio::sync::mpsc::unbounded_channel().0,
                        close: tokio::sync::mpsc::unbounded_channel().0,
                        stats,
                    });
            }
            Ok(Box::new(Preview {
                app,
                virtual_displays: crate::virtual_display_ui::State::generated_preview(),
                output,
                surface,
                frames: 0,
                click: None,
                saved,
                started: std::time::Instant::now(),
            }))
        }),
    )
    .unwrap();
    assert!(check.load(Ordering::Acquire));
}

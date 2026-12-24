//! GUI panel and background downloader for centralized `<app_dir>/ai/` models & ONNX Runtime.
use eframe::egui::{self, RichText};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use uu_core::ai_models::{
    self, AssetKind, BuiltinAsset, MirrorPreference, BUILTIN_ASSETS,
};

#[derive(Clone, Debug)]
struct DownloadProgress {
    received: u64,
    total: Option<u64>,
    bytes_per_sec: f64,
    route_label: String,
}

#[derive(Default)]
struct ManagerState {
    mirror_pref: MirrorPreference,
    active_downloads: HashMap<&'static str, DownloadProgress>,
    last_message: Option<(bool, String)>, // (is_error, text)
    last_sync_key: Option<(String, String, u64)>,
}

static STATE: OnceLock<Mutex<ManagerState>> = OnceLock::new();
static ASSET_REVISION: AtomicU64 = AtomicU64::new(1);
static DETECTED_VENDOR: OnceLock<u32> = OnceLock::new();

fn state() -> &'static Mutex<ManagerState> {
    STATE.get_or_init(|| Mutex::new(ManagerState::default()))
}

fn gpu_vendor_id() -> u32 {
    *DETECTED_VENDOR.get_or_init(uu_core::video_enhance::primary_gpu_vendor_id)
}

fn bump_revision() {
    ASSET_REVISION.fetch_add(1, Ordering::AcqRel);
}

/// Ensures the native D3D11 enhancement engine is synchronized with the active
/// `<app_dir>/ai/` runtime, selected models, and ArtCNN shader weights.
/// Cheap (single key check) so it can safely be called each frame.
pub fn ensure_synced(sr_model_file: &str, vfi_model_file: &str) {
    let rev = ASSET_REVISION.load(Ordering::Acquire);
    let key = (sr_model_file.to_owned(), vfi_model_file.to_owned(), rev);
    {
        let mut st = state().lock().unwrap();
        if st.last_sync_key.as_ref() == Some(&key) {
            return;
        }
        st.last_sync_key = Some(key);
    }
    let root = ai_models::ai_root();
    ai_models::sync_to_native_engine(&root, sr_model_file, vfi_model_file);
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn open_ai_folder(root: &PathBuf) {
    let _ = ai_models::ensure_layout(root);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe").arg(root).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(root).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(root).spawn();
    }
}

fn start_download(ctx: egui::Context, asset: &'static BuiltinAsset, pref: MirrorPreference) {
    {
        let mut st = state().lock().unwrap();
        if st.active_downloads.contains_key(asset.id) {
            return;
        }
        st.active_downloads.insert(
            asset.id,
            DownloadProgress {
                received: 0,
                total: Some(asset.size_hint_bytes),
                bytes_per_sec: 0.0,
                route_label: String::new(),
            },
        );
        st.last_message = None;
    }
    ctx.request_repaint();

    std::thread::spawn(move || {
        let result = download_worker(&ctx, asset, pref);
        let mut st = state().lock().unwrap();
        st.active_downloads.remove(asset.id);
        match result {
            Ok(dest) => {
                bump_revision();
                st.last_message = Some((
                    false,
                    format!(
                        "{}: {}",
                        uu_i18n::text("已完成下载并安装"),
                        dest.file_name().and_then(|s| s.to_str()).unwrap_or(asset.display_name)
                    ),
                ));
            }
            Err(err) => {
                st.last_message = Some((
                    true,
                    format!("{} ({}): {err}", uu_i18n::text("下载失败"), asset.display_name),
                ));
            }
        }
        drop(st);
        ctx.request_repaint();
    });
}

fn download_worker(
    ctx: &egui::Context,
    asset: &'static BuiltinAsset,
    pref: MirrorPreference,
) -> anyhow::Result<PathBuf> {
    let root = ai_models::ai_root();
    ai_models::ensure_layout(&root)?;
    let urls = ai_models::candidate_urls(asset.url, pref, None);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let client = reqwest::Client::builder()
            .user_agent("Eclipse-Remote/AI-Model-Manager")
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(600))
            .build()?;

        let mut last_err = anyhow::anyhow!("no candidate URLs");
        for url in &urls {
            let route_label = url::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .unwrap_or_else(|| "remote".into());
            {
                let mut st = state().lock().unwrap();
                if let Some(p) = st.active_downloads.get_mut(asset.id) {
                    p.received = 0;
                    p.route_label = route_label.clone();
                }
            }
            ctx.request_repaint();

            let mut resp = match client.get(url).send().await {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    last_err = anyhow::anyhow!("{route_label} HTTP {}", r.status());
                    continue;
                }
                Err(e) => {
                    last_err = anyhow::anyhow!("{route_label}: {e}");
                    continue;
                }
            };

            let total = resp.content_length().or(Some(asset.size_hint_bytes));
            let tmp_path = root.join(format!(".dl-{}.tmp", asset.id));
            let mut file = match File::create(&tmp_path) {
                Ok(f) => f,
                Err(e) => {
                    last_err = e.into();
                    continue;
                }
            };

            let started = Instant::now();
            let mut last_ui = Instant::now();
            let mut received = 0u64;
            let mut stream_err = None;
            loop {
                match resp.chunk().await {
                    Ok(Some(bytes)) => {
                        if let Err(e) = file.write_all(&bytes) {
                            stream_err = Some(anyhow::Error::from(e));
                            break;
                        }
                        received += bytes.len() as u64;
                        if last_ui.elapsed() >= Duration::from_millis(120) {
                            let secs = started.elapsed().as_secs_f64().max(0.05);
                            let mut st = state().lock().unwrap();
                            if let Some(p) = st.active_downloads.get_mut(asset.id) {
                                p.received = received;
                                p.total = total;
                                p.bytes_per_sec = received as f64 / secs;
                            }
                            drop(st);
                            ctx.request_repaint();
                            last_ui = Instant::now();
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        stream_err = Some(anyhow::anyhow!("{route_label}: {e}"));
                        break;
                    }
                }
            }
            let _ = file.flush();
            drop(file);

            if let Some(err) = stream_err {
                let _ = fs::remove_file(&tmp_path);
                last_err = err;
                continue;
            }
            if received == 0 {
                let _ = fs::remove_file(&tmp_path);
                last_err = anyhow::anyhow!("{route_label}: empty response");
                continue;
            }

            let installed = ai_models::install_downloaded_payload(&root, asset, &tmp_path);
            let _ = fs::remove_file(&tmp_path);
            match installed {
                Ok(dest) => return Ok(dest),
                Err(err) => {
                    last_err = err;
                    continue;
                }
            }
        }
        Err(last_err)
    })
}

fn import_local_dialog(kind: AssetKind) {
    let mut dialog = rfd::FileDialog::new();
    dialog = match kind {
        AssetKind::Runtime => dialog
            .set_title(uu_i18n::text("选择 ONNX Runtime 推理引擎文件"))
            .add_filter("ONNX Runtime", &["dll", "so", "nupkg", "zip", "tgz", "gz"]),
        _ => dialog
            .set_title(uu_i18n::text("选择本地 ONNX 模型文件 (.onnx)"))
            .add_filter("ONNX Model", &["onnx"]),
    };
    let Some(path) = dialog.pick_file() else {
        return;
    };
    let root = ai_models::ai_root();
    let res = ai_models::import_local_file(&root, kind, &path);
    let mut st = state().lock().unwrap();
    match res {
        Ok(dest) => {
            bump_revision();
            st.last_message = Some((
                false,
                format!(
                    "{}: {}",
                    uu_i18n::text("已导入到 ai 目录"),
                    dest.file_name().and_then(|s| s.to_str()).unwrap_or("")
                ),
            ));
        }
        Err(err) => {
            st.last_message = Some((true, format!("{}: {err}", uu_i18n::text("导入失败"))));
        }
    }
}

/// Renders the centralized `<app_dir>/ai/` model & runtime manager inside the Video Settings page.
pub fn render_manager_section(
    ui: &mut egui::Ui,
    enhance: &mut uu_core::video_enhance::VideoEnhanceConfig,
) {
    let root = ai_models::ai_root();
    let pal = crate::theme::palette(ui.visuals());
    let vendor_id = gpu_vendor_id();
    let installed_sr = ai_models::list_installed_models(&root, AssetKind::SuperResolution);
    let installed_vfi = ai_models::list_installed_models(&root, AssetKind::FrameInterpolation);
    let runtime_installed = ai_models::resolve_runtime_library(&root);

    // 1) Active model pickers (auto or explicit .onnx from ai/models/{sr,vfi}/)
    egui::Grid::new("settings-ai-model-pickers")
        .num_columns(2)
        .spacing([24.0, 10.0])
        .show(ui, |ui| {
            ui.label(uu_i18n::text("超分模型选择"));
            let sr_current = if enhance.super_resolution.sr_model_file.is_empty() {
                uu_i18n::text("自动选择已安装最佳").to_owned()
            } else {
                enhance.super_resolution.sr_model_file.clone()
            };
            egui::ComboBox::from_id_salt("ai-sr-model-picker")
                .selected_text(sr_current)
                .show_ui(ui, |ui| {
                    if crate::theme::selectable_value(
                        ui,
                        &mut enhance.super_resolution.sr_model_file,
                        String::new(),
                        uu_i18n::text("自动选择已安装最佳"),
                    )
                    .changed()
                    {
                        bump_revision();
                    }
                    for model in &installed_sr {
                        let label = format!("{} ({})", model.file_name, format_bytes(model.size_bytes));
                        if crate::theme::selectable_value(
                            ui,
                            &mut enhance.super_resolution.sr_model_file,
                            model.file_name.clone(),
                            label,
                        )
                        .changed()
                        {
                            bump_revision();
                        }
                    }
                });
            ui.end_row();

            ui.label(uu_i18n::text("补帧模型选择"));
            let vfi_current = if enhance.frame_gen.vfi_model_file.is_empty() {
                uu_i18n::text("自动（有 RIFE 用 RIFE，否则金字塔光流）").to_owned()
            } else {
                enhance.frame_gen.vfi_model_file.clone()
            };
            egui::ComboBox::from_id_salt("ai-vfi-model-picker")
                .selected_text(vfi_current)
                .show_ui(ui, |ui| {
                    if crate::theme::selectable_value(
                        ui,
                        &mut enhance.frame_gen.vfi_model_file,
                        String::new(),
                        uu_i18n::text("自动（有 RIFE 用 RIFE，否则金字塔光流）"),
                    )
                    .changed()
                    {
                        bump_revision();
                    }
                    for model in &installed_vfi {
                        let label = format!("{} ({})", model.file_name, format_bytes(model.size_bytes));
                        if crate::theme::selectable_value(
                            ui,
                            &mut enhance.frame_gen.vfi_model_file,
                            model.file_name.clone(),
                            label,
                        )
                        .changed()
                        {
                            bump_revision();
                        }
                    }
                });
            ui.end_row();
        });

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(6.0);

    // 2) Centralized `<app_dir>/ai/` path + GPU tier recommendation + mirror preference
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(uu_i18n::text("AI 模型与推理引擎管理（集中存放于程序目录 ai/）"))
                .strong(),
        );
        if ui.button(uu_i18n::text("打开 ai 目录")).clicked() {
            open_ai_folder(&root);
        }
        if ui.button(uu_i18n::text("刷新")).clicked() {
            bump_revision();
        }
    });
    ui.label(
        RichText::new(format!("{} {}", uu_i18n::text("存储路径："), root.display()))
            .small()
            .color(pal.muted),
    );
    ui.label(
        RichText::new(ai_models::recommended_summary_for_vendor(vendor_id))
            .small()
            .color(pal.accent),
    );

    let (mirror_pref, downloads_snap, last_msg) = {
        let mut st = state().lock().unwrap();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(uu_i18n::text("下载线路：")).small());
            crate::theme::radio_value(
                ui,
                &mut st.mirror_pref,
                MirrorPreference::MirrorFirst,
                uu_i18n::text("国内镜像优先（推荐）"),
            );
            crate::theme::radio_value(
                ui,
                &mut st.mirror_pref,
                MirrorPreference::DirectFirst,
                uu_i18n::text("直连优先"),
            );
            crate::theme::radio_value(
                ui,
                &mut st.mirror_pref,
                MirrorPreference::DirectOnly,
                uu_i18n::text("仅直连"),
            );
        });
        (
            st.mirror_pref,
            st.active_downloads.clone(),
            st.last_message.clone(),
        )
    };

    if let Some((is_err, msg)) = last_msg {
        let color = if is_err { pal.danger } else { pal.success };
        ui.label(RichText::new(msg).small().color(color));
    }

    ui.add_space(6.0);

    // 3) Asset catalog list (Runtime + SR models + VFI models)
    for asset in BUILTIN_ASSETS {
        if !asset.platform.matches_current() {
            continue;
        }
        let installed_size = asset.installed_bytes(&root);
        let dl = downloads_snap.get(asset.id);
        let needs_runtime = asset.kind != AssetKind::Runtime
            && !asset.native_shader_capable
            && runtime_installed.is_none();

        egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::symmetric(10.0, 6.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(asset.display_name).strong());
                    ui.label(
                        RichText::new(format!(
                            "[{} · {} · {}]",
                            asset.tier.label(),
                            asset.license,
                            format_bytes(installed_size.unwrap_or(asset.size_hint_bytes))
                        ))
                        .small()
                        .color(pal.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(p) = dl {
                            let pct = p
                                .total
                                .filter(|&t| t > 0)
                                .map(|t| (p.received as f32 / t as f32).clamp(0.0, 1.0))
                                .unwrap_or(0.0);
                            let speed = if p.bytes_per_sec > 1024.0 {
                                format!("{}/s", format_bytes(p.bytes_per_sec as u64))
                            } else {
                                String::new()
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{} {:.0}% {}",
                                    uu_i18n::text("下载中"),
                                    pct * 100.0,
                                    speed
                                ))
                                .small()
                                .color(pal.accent),
                            );
                        } else if installed_size.is_some() {
                            if ui.small_button(uu_i18n::text("删除")).clicked() {
                                if let Err(err) =
                                    ai_models::delete_asset_file(&root, &asset.dest_path(&root))
                                {
                                    state().lock().unwrap().last_message =
                                        Some((true, format!("{}: {err}", uu_i18n::text("删除失败"))));
                                } else {
                                    bump_revision();
                                    state().lock().unwrap().last_message = Some((
                                        false,
                                        format!("{}: {}", uu_i18n::text("已删除"), asset.file_name()),
                                    ));
                                }
                            }
                            ui.label(
                                RichText::new(uu_i18n::text("已安装"))
                                    .small()
                                    .color(pal.success),
                            );
                        } else if ui.small_button(uu_i18n::text("一键下载")).clicked() {
                            start_download(ui.ctx().clone(), asset, mirror_pref);
                        }
                    });
                });
                if let Some(p) = dl {
                    let frac = p
                        .total
                        .filter(|&t| t > 0)
                        .map(|t| (p.received as f32 / t as f32).clamp(0.0, 1.0))
                        .unwrap_or(0.0);
                    ui.add(egui::ProgressBar::new(frac).desired_height(6.0));
                } else if needs_runtime && installed_size.is_some() {
                    ui.label(
                        RichText::new(uu_i18n::text("提示：该模型需先下载上方的 ONNX Runtime 推理引擎才能运行。"))
                            .small()
                            .color(pal.warning),
                    );
                }
            });
    }

    ui.add_space(6.0);
    // 4) Offline local import controls
    ui.horizontal_wrapped(|ui| {
        if ui.button(uu_i18n::text("导入本地超分模型 (.onnx)")).clicked() {
            import_local_dialog(AssetKind::SuperResolution);
        }
        if ui.button(uu_i18n::text("导入本地补帧模型 (.onnx)")).clicked() {
            import_local_dialog(AssetKind::FrameInterpolation);
        }
        if ui.button(uu_i18n::text("导入本地推理引擎")).clicked() {
            import_local_dialog(AssetKind::Runtime);
        }
    });

    ensure_synced(
        &enhance.super_resolution.sr_model_file,
        &enhance.frame_gen.vfi_model_file,
    );
}

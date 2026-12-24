//! Native invitation entry and session attachment, independent of an account login.
use super::{
    sessions::{ConnectionTarget, StreamTarget},
    App,
};
use eframe::egui;
use std::{path::PathBuf, sync::Arc};
use uu_core::capabilities::Capability;

pub(super) const HAS_HDR_OUTPUT: bool = cfg!(any(windows, all(target_os = "linux", feature = "vaapi")));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamColor {
    Waiting,
    Sdr,
    Hdr10,
    ToneMapped,
}

impl StreamColor {
    fn from_signal(negotiated_hdr: bool, hdr_output: bool) -> Self {
        match (negotiated_hdr, hdr_output) {
            (false, _) => Self::Sdr,
            (true, false) => Self::ToneMapped,
            (true, true) => Self::Hdr10,
        }
    }
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Waiting => "—",
            Self::Sdr => "SDR",
            Self::Hdr10 => "HDR10",
            Self::ToneMapped => "HDR10 → SDR",
        }
    }
    pub(super) fn description(self) -> &'static str {
        match self {
            Self::Waiting => uu_i18n::text("连接中…"),
            Self::Sdr => uu_i18n::text("当前 SDR；HDR 需要两端显示输出和编解码支持"),
            Self::Hdr10 => uu_i18n::text("当前 HDR10 · 10 位 PQ / BT.2020"),
            Self::ToneMapped => uu_i18n::text("当前 HDR10 → SDR 映射"),
        }
    }
}

pub(super) struct NativeUi {
    #[cfg(all(target_os="linux", feature="vaapi"))]
    pub(super) hdr_output: Option<uu_core::native_color::output::WindowRequests>,
    pub open: bool,
    path: String,
    notice: String,
    request_control:bool,
    pub(super) fallback:Option<uu_core::native_quality::Fallback>,
    pub(super) feedback:super::ui_feedback::Feedback,
    rate_preference:Option<Option<uu_core::native_quality::RateMode>>,
    assistance: Option<(PathBuf, uu_core::internet::Settings)>,
}
impl Default for NativeUi {
    fn default()->Self{Self{#[cfg(all(target_os="linux", feature="vaapi"))] hdr_output:None,open:false,path:String::new(),notice:String::new(),request_control:true,fallback:None,feedback:Default::default(),rate_preference:None,assistance:None}}
}
impl NativeUi {
    pub(super) fn is_assistance(&self) -> bool { self.assistance.is_some() }

    pub(super) fn live_rate(&mut self,requested:Option<uu_core::native_quality::RateMode>,initial:Option<uu_core::native_quality::RateMode>,response:uu_core::native_quality::RateResponse,current:Option<uu_core::native_quality::RateMode>)->uu_core::native_quality::RateMode {
        let previous=self.rate_preference.replace(requested).unwrap_or(initial);
        if previous!=requested {requested.unwrap_or(response.default)}else{current.unwrap_or(response.applied)}
    }
}
pub(super) fn fallback_message(fallback:uu_core::native_quality::Fallback)->String {
    let codec=match fallback.applied_codec {uu_core::native::VideoCodec::H264=>"H.264",uu_core::native::VideoCodec::Hevc=>"HEVC",uu_core::native::VideoCodec::Av1=>"AV1",uu_core::native::VideoCodec::Pyrowave=>"PyroWave"};
    uu_i18n::format!("优先设置暂不可用，已自动使用 {} / {}",codec,fallback.applied_rate.label())
}
impl App {
    pub(super) fn change_remote_hdr(&mut self, enabled: Option<bool>) {
        use super::ui_feedback::{Kind, Scope};
        let result = self.controller.as_ref()
            .filter(|_| self.displays.ready() && !self.controller.closing())
            .ok_or_else(|| uu_i18n::text("当前远端显示器已不可用"))
            .and_then(|handle| handle.stats.remote_hdr.change(enabled));
        match result {
            Ok(()) => self.native_ui.feedback.report(Scope::Stream, Kind::Progress, uu_i18n::text("正在等待远端 HDR 确认")),
            Err(error) => self.native_ui.feedback.error(Scope::Stream, error),
        }
    }

    pub(super) fn poll_remote_hdr(&mut self) {
        use super::ui_feedback::{Kind, Scope};
        let Some(result) = self.controller.as_ref().and_then(|handle| handle.stats.remote_hdr.take_result()) else { return; };
        match result {
            Ok(color) if color.enabled && !color.active => self.native_ui.feedback.report(
                Scope::Stream, Kind::Info, uu_i18n::text("远端 HDR 已启用，Windows 尚未激活 HDR 输出")),
            Ok(color) => self.native_ui.feedback.success(Scope::Stream, if color.enabled {
                uu_i18n::text("已开启远端 HDR")
            } else {
                uu_i18n::text("已关闭远端 HDR")
            }),
            Err(error) => self.native_ui.feedback.error(Scope::Stream, error),
        }
    }

    pub(super) fn stream_color(&self, ctx: &egui::Context) -> StreamColor {
        let Some(controller) = self.controller.as_ref() else { return StreamColor::Waiting };
        let hdr = controller.stats.native_hdr_response.lock().unwrap().is_some();
        if !hdr { return StreamColor::Sdr; }
        match eframe::glow_presentation::displayed_hdr_for(ctx, ctx.viewport_id()) {
            Some(hdr_target) => StreamColor::from_signal(hdr, hdr_target),
            None => StreamColor::Waiting,
        }
    }

    pub(super) fn client_stats(&mut self,transport:&str)->Arc<uu_core::media::MediaStats> {
        self.native_ui.fallback=None;self.native_ui.feedback.clear();
        self.native_ui.rate_preference=None;
        self.resolve_frame_rate();
        let stats = Arc::new(uu_core::media::MediaStats::default());
        if transport == "native" {
            stats.remote_privacy.configure(self.preferences.remote_privacy);
            stats.desktop_lock.prefer_exit_lock(self.preferences.exit_lock);
        }
        let cursor_context=self.context.clone();
        stats.native_cursor.set_waker(move||cursor_context.request_video_frame());
        stats.pairing.enable_choices();
        let kind=self.decoder_kind();
        let _=stats.decoder_preference.set(kind);
        let _=stats.native_quality_request.set(self.native_quality_request());
        let _=stats.native_rate_request.set(uu_core::native_quality::RateRequest{selection:self.preferences.rate_control});
        let _=stats.fec_request.set(self.preferences.fec_percent.min(50));
        let _=stats.native_hdr_requested.set(self.preferences.hdr);
        #[cfg(all(target_os="linux", feature="vaapi"))]
        {
            self.native_ui.hdr_output=None;
            if transport=="native" && self.preferences.hdr && kind!=uu_core::media::DecoderKind::Software
                && !matches!(self.preferences.codec, super::settings::CodecPreference::H264 | super::settings::CodecPreference::Pyrowave) {
                let route=self.context.clone();
                let (request, window) = uu_core::native_color::output::channel(move || route.request_repaint());
                let _=stats.native_hdr_output.set(request);
                self.native_ui.hdr_output=Some(window);
            }
        }
        #[cfg(windows)]
        if (self.preferences.hdr && !matches!(
                self.preferences.codec,
                super::settings::CodecPreference::H264 | super::settings::CodecPreference::Pyrowave
            ) || self.preferences.video_enhance.auto_hdr.placement.is_enabled())
            && kind != uu_core::media::DecoderKind::Software
        {
            if let Some(gl) = self.video_gl.clone() {
                match super::video_hdr::enable_for_stream(&self.context, gl, self.preferences.vsync) {
                    Ok(capable) => stats
                        .native_hdr_capable
                        .store(capable, std::sync::atomic::Ordering::Release),
                    Err(error) => stats
                        .diagnostics
                        .record(serde_json::json!({"event":"hdr_presentation_unavailable","reason":error})),
                }
            }
        }
        if self.preferences.video_enhance.any_enabled() {
            let _ = stats.native_enhance_request.set(uu_core::video_enhance::Offer {
                config: self.preferences.video_enhance.clone(),
                client_hdr_output: stats
                    .native_hdr_capable
                    .load(std::sync::atomic::Ordering::Acquire),
            });
        }
        if kind==uu_core::media::DecoderKind::Software {let _=stats.native_codec_capabilities.set(vec![uu_core::native::VideoCodec::H264]);}
        stats.audio.volume.store(self.preferences.volume,std::sync::atomic::Ordering::Release);
        stats.audio.muted.store(self.preferences.muted,std::sync::atomic::Ordering::Release);
        stats.audio.parked.store(self.audio_parked,std::sync::atomic::Ordering::Release);
        if let Some(config) = &self.config {
            stats.diagnostics.start([config.state_dir.join("diagnostics")]);
        }
        stats.diagnostics.record(
            serde_json::json!({"event":"client","transport":transport,"build":self.build_label}),
        );
        stats
            .clipboard
            .enabled
            .store(false, std::sync::atomic::Ordering::Release);
        stats
            .clipboard
            .available
            .store(cfg!(any(windows,target_os="linux")), std::sync::atomic::Ordering::Release);
        stats
    }
    pub(super) fn attach_controller(&mut self,handle:uu_core::controller::ControllerHandle) {
        self.virtual_display.reset_remote();
        if let Some(target)=self.stream_target.as_ref().and_then(|target|target.connection.virtual_display()).filter(|_|self.displays.awaiting_virtual()) {
            self.virtual_display.prepare_startup_with_lifetime(target.spec,target.persistent);
        }
        let context=self.context.clone();handle.frames.enable_planar();handle.frames.set_waker(move||context.request_video_frame());
        if let Err(error)=super::clipboard::start_following(handle.stats.clipboard.clone(),self.clipboard_window.clone()){handle.stats.clipboard.available.store(false,std::sync::atomic::Ordering::Release);handle.stats.clipboard.status(error.to_string());}
        handle.stats.audio.parked.store(self.audio_parked,std::sync::atomic::Ordering::Release);
        self.performance.arm();
        self.controller=crate::connection::Controller::new(handle);
        if self.workspace_tabs.is_some() {self.window_sizing.borrow_mut().begin_view();}
        else {self.window_sizing.borrow_mut().begin_stream();}
        self.input_capture.request();
        if self.active_session&&!self.fullscreen&&!self.context.input(|input|input.viewport().maximized==Some(true)||input.viewport().fullscreen==Some(true)) {self.context.send_viewport_cmd(egui::ViewportCommand::Maximized(false));}
        self.status=uu_i18n::text("连接中…").into();
    }

    pub(super) fn uses_engine_controls(&self)->bool {self.stream_target.is_some()}
    pub(super) fn supports_remote(&self, capability: Capability) -> bool {
        self.controller
            .as_ref()
            .map(|h| h.stats.capabilities.allows(capability))
            .unwrap_or(!self.uses_engine_controls())
    }
    pub(super) fn native_input_available(&self)->bool {
        self.uses_engine_controls()&&self.controller.as_ref().is_some_and(|h|h.stats.native_input_available.load(std::sync::atomic::Ordering::Acquire))
    }
    pub(super) fn server_managed_media(&self)->bool {
        self.uses_engine_controls()&&self.controller.as_ref().is_some_and(|h|h.stats.server_managed.load(std::sync::atomic::Ordering::Acquire))
    }
    /// Local input controls remain configurable while a menu, lost focus or
    /// view-only policy temporarily relinquishes the remote control grant.
    pub(super) fn input_controls_available(&self) -> bool {
        self.supports_remote(Capability::Input) || self.native_input_available()
    }
    pub(super) fn send_native(&mut self,command:uu_core::native_input::InputCommand) {
        use uu_core::native_input::InputCommand as I;
        let release=matches!(command,I::Key{pressed:false,..}|I::Button{pressed:false,..}|I::ReleaseAll{});
        if (!self.input_ready()||self.view_only)&&!release{return;}
        let failed=self.controller.as_ref().and_then(|h|h.native_input.as_ref()).is_some_and(|sender|sender.send(command).is_err());
        if failed {
            if let Some(h)=self.controller.as_ref(){h.stats.input_send_errors.fetch_add(1,std::sync::atomic::Ordering::Relaxed);}
            self.recover_input("native_queue_reset");
        }
    }
    pub(super) fn open_native(&mut self) {
        self.native_host.open = false;
        self.native_ui.open = true;
        self.native_ui.notice.clear();
    }
    pub(super) fn native_ui(&mut self, ctx: &egui::Context) {
        if self.stream_target.is_none() {
            let dropped = ctx.input(|input| {
                input
                    .raw
                    .dropped_files
                    .iter()
                    .find_map(|file| file.path.clone())
            });
            if let Some(path) = dropped {
                if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(".eclipse-invite.json"))
                {
                    self.native_ui.path = path.display().to_string();
                    self.open_native();
                }
            }
        }
        if !self.native_ui.open {
            return;
        }
        let mut open = true;
        let mut connect = false;
        let mut share = false;
        crate::ui::back::window(ctx, "native-connect", uu_i18n::text("原生直连"), &mut open)
            .frame(egui::Frame::window(&ctx.style()).fill(super::theme::palette(&ctx.style().visuals).overlay).rounding(super::theme::RADIUS).inner_margin(14.0))
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                if ui.add(crate::theme::secondary_button(uu_i18n::text("共享此设备 →"))).clicked(){ share = true; }
                ui.add_space(8.0);
                ui.label(uu_i18n::text("使用主机生成的邀请，不需要登录账号。"));
                ui.add_space(10.0);
                ui.label(uu_i18n::text("将邀请文件拖入窗口，或填写文件路径："));
                let edited = ui.add_sized(
                    [420.0, 30.0],
                    crate::theme::Input::new(&mut self.native_ui.path)
                        .hint_text("session.eclipse-invite.json"),
                );
                if edited.changed() {
                    self.native_ui.notice.clear();
                }
                ui.add_space(8.0);
                crate::theme::switch(ui,&mut self.native_ui.request_control,uu_i18n::text("请求输入控制（需主机允许）"));
                ui.weak(uu_i18n::text("未获主机许可时仅观看；画质由主机设置。"));
                if !self.native_ui.notice.is_empty() {
                    ui.colored_label(super::theme::palette(ui.visuals()).danger, &self.native_ui.notice);
                }
                ui.add_space(12.0);
                if ui
                    .add_enabled(
                        !self.native_ui.path.trim().is_empty(),
                        super::theme::primary_button(uu_i18n::text("打开共享画面")).min_size(egui::vec2(140.0, 32.0)),
                    )
                    .clicked()
                {
                    connect = true;
                }
            });
        self.native_ui.open = open;
        if share { self.open_native_host(); return; }
        if connect {
            self.open_native_window();
        }
    }
    fn open_native_window(&mut self) {
        let path = PathBuf::from(self.native_ui.path.trim().trim_matches('"'));
        let result = (|| -> anyhow::Result<bool> {
            let invitation = uu_core::native_pairing::Invitation::load(&path)?;
            drop(invitation);
            let target = StreamTarget {
                connection: ConnectionTarget::NativeInvitation(path.canonicalize()?),
                alias: uu_i18n::text("原生直连").into(),
                view_only: !self.native_ui.request_control,
            };
            Ok(self
                .sessions
                .open(&std::env::current_exe()?, &target, self.platform.origin())?)
        })();
        match result {
            Ok(opened) => {
                self.native_ui.open = false;
                self.status = if opened {
                    uu_i18n::text("已打开原生串流窗口")
                } else {
                    uu_i18n::text("原生串流窗口已打开")
                }
                .into();
            }
            Err(error) => self.native_ui.notice = uu_i18n::format!("无法使用邀请：{error}"),
        }
    }
    pub(super) fn connect_native_loopback(&mut self) {
        self.remote_admin_ui=Default::default();
        self.view_only=true;
        let stats=self.client_stats("native");
        let config=self.workspace.book.sharing.native();
        match uu_core::native_controller::spawn_loopback(config,stats) {
            Ok(handle)=>self.attach_controller(handle),
            Err(error)=>self.status=uu_i18n::format!("原生连接失败：{error}"),
        }
    }
    pub(super) fn connect_native(&mut self, path: PathBuf) {
        self.connect_native_source(Some(path),None,None,None);
    }
    pub(super) fn connect_native_device(&mut self,id:String){self.connect_native_source(None,Some(id),None,None);}
    pub(super) fn connect_native_internet(&mut self,path:PathBuf){self.connect_native_source(None,None,Some(path),None);}
    pub(super) fn connect_native_profile(&mut self,path:PathBuf){self.connect_native_source(None,None,None,Some(path));}
    fn connect_native_source(&mut self,path:Option<PathBuf>,device:Option<String>,internet:Option<PathBuf>,profile:Option<PathBuf>){
        self.remote_admin_ui=Default::default();
        if self.native_ui.assistance.as_ref().is_some_and(|(path, _)| Some(path) != internet.as_ref()) {
            self.native_ui.assistance = None;
        }
        let stats=self.client_stats("native");
        if let Some(target) = &self.mirror_target {
            if let Err(error) = target.require(&stats.native_displays) {
                self.status = error.to_string();
                self.displays.notice = self.status.clone();
                return;
            }
        }
        let requested=!self.view_only && self.displays.ready();
        let initial=self.stream_target.as_ref().and_then(|target|self.displays.initial_request(&target.connection));
        if let Some(initial)=initial {
            if let Err(error)=stats.native_displays.request_initial(initial) {
                self.status=error.to_string();self.displays.notice=self.status.clone();return;
            }
        } else if let Some(source) = self.displays.layout.last_source() {
            stats.native_displays.prefer_initial_source(source);
        }
        let result=if let Some(path)=profile {
            (||->anyhow::Result<_>{
                let config=self.config.clone().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("无法读取设备配置目录")))?;
                let launch=uu_core::device_book::Launch::read(&path)?;
                uu_core::native_controller::spawn_profile(launch,config,stats,requested)
            })()
        }else if let Some(profile)=internet {
            (|| -> anyhow::Result<_> {
                let config=self.config.clone().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("无法读取连接配置目录")))?;
                let settings = if let Some((_, cached)) = &self.native_ui.assistance {
                    cached.clone()
                } else {
                    let mut settings = super::internet_ui::read_profile(&profile)?;
                    settings.consume_assistance_ticket(&config)?;
                    if settings.assistance.is_some() {
                        self.native_ui.assistance = Some((profile, settings.clone()));
                    }
                    settings
                };
                self.performance.internet_profile=crate::stream_report::internet_profile(&self.workspace.book,&settings);
                uu_core::native_controller::spawn_internet(settings,config,stats,requested)
            })()
        }else if let Some(id)=device {
            self.config.as_ref().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("无法确定原生设备配置目录"))).and_then(|config|uu_core::native_controller::spawn_device(config.at("native-lan/paired-devices.json"),id,stats,requested))
        }else{uu_core::native_controller::spawn_with_input(path.unwrap(),stats,requested)};
        match result {
            Ok(handle)=>self.attach_controller(handle),
            Err(error) => self.status = uu_i18n::format!("原生连接失败：{error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::native_quality::{RateMode::{Cbr,Vbr},RateResponse};
    #[test]
    fn negotiated_video_and_current_output_determine_color_label() {
        use super::StreamColor;
        assert_eq!(StreamColor::from_signal(false, true).label(), "SDR");
        assert_eq!(StreamColor::from_signal(true, true).label(), "HDR10");
        assert_eq!(StreamColor::from_signal(true, false).label(), "HDR10 → SDR");
        assert_eq!(StreamColor::Waiting.label(), "—");
    }
    #[test]
    fn unrelated_quality_updates_keep_the_applied_fallback_rate_and_explicit_changes_retry() {
        let mut ui=NativeUi::default();let response=RateResponse{default:Vbr,applied:Cbr};
        assert_eq!(ui.live_rate(Some(Vbr),Some(Vbr),response,Some(Cbr)),Cbr);
        assert_eq!(ui.live_rate(Some(Vbr),Some(Vbr),response,Some(Cbr)),Cbr);
        assert_eq!(ui.live_rate(Some(Cbr),Some(Vbr),response,Some(Cbr)),Cbr);
        assert_eq!(ui.live_rate(Some(Vbr),Some(Vbr),response,Some(Cbr)),Vbr);
        assert_eq!(ui.live_rate(Some(Vbr),Some(Vbr),response,Some(Cbr)),Cbr);
    }
}

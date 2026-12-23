//! Collect a bounded snapshot; layout and hover presentation share one model.
use eframe::egui::{self, Rect};
use std::{sync::atomic::Ordering::Relaxed,time::Instant};
use crate::hud_panel::{Counters,Layout,Metrics};

#[derive(Default)]
pub(super) struct Cache {
    key:Option<(u32,u32,u32,u32,u32,u64)>,
    updated:Option<Instant>,
    metrics:Metrics,
    layout:Option<Layout>,
    hover:crate::hud_panel::HoverCard,
    history:crate::hud_panel::History,
    statistics:crate::hud_panel::Statistics,
    history_owner:std::sync::Weak<uu_core::media::MediaStats>,
}
impl Cache {
    pub(super) fn latest(&self)->&Metrics {&self.metrics}
    pub(super) fn control_rect(&self) -> Option<Rect> { self.hover.bounds }
    pub(super) fn keyboard_owned(&self)->bool {self.hover.keyboard_owned()}
    pub(super) fn update_keyboard_owner(&mut self, focused: bool, events: &[egui::Event]) {
        self.hover.update_keyboard_owner(focused, events);
    }
    pub(super) fn hide(&mut self) {self.hover.hide();}
    pub(super) fn invalidate(&mut self) {self.key=None;self.updated=None;self.hover=Default::default();}
    fn clear_history(&mut self,now:Instant,generation:[u64;2]) {
        self.history=Default::default();
        self.statistics=Default::default();
        (self.metrics.statistics,self.metrics.statistics_coverage)=self.statistics.record(now,generation,&self.metrics.counters);
        self.metrics.history=Default::default();
        self.metrics.continuity=None;self.metrics.continuity_windows=Default::default();
        self.key=None;self.layout=None;
    }
}
impl super::App {
    pub(super) fn sample_hud(&mut self, ctx: &egui::Context) {
        let Some(controller)=self.controller.as_ref() else{return;};
        let s=&controller.stats;
        let (w,h)=self.textures.get(&self.selected_track).map(|t|(t.size()[0] as u32,t.size()[1] as u32)).unwrap_or_else(||s.res());
        if self.hud_cache.updated.is_none_or(|t|t.elapsed().as_millis()>=500) {
            let native=s.native_timing.snapshot();
            let video_e2e=s.video_e2e.snapshot();
            let input_latency=s.video_e2e.input_latency();
            let input_latency=if input_latency.generation==video_e2e.generation {input_latency}else{Default::default()};
            let network_totals=s.network_loss.lock().unwrap().clone();
            let network=network_totals.clone().filter(|v|v.fresh());
            let host=native.host.and_then(|v|v.video);
            let updated=s.rtt_updated_ms.load(Relaxed);
            let fresh=updated!=0&&uu_core::time::now_ms().saturating_sub(updated)<5000;
            let received=s.packets.load(Relaxed)>0;
            let decoded=s.decoded_total.load(Relaxed)>0;
            let ms=|v:u32|v as f32/1000.;
            let configured=s.configured_fps.load(Relaxed);
            let decoder=s.decoder_report();
            let confirmed = s.native_displays.confirmed_mode();
            let (source_hz, source_millihz) = {
                let screens = s.remote_screens.lock().unwrap();
                let screen = screens.for_track(self.selected_track);
                let exact = confirmed.as_ref().filter(|mode| {
                    screen.is_some_and(|screen| screen.id == mode.id && screen.display_name == mode.source)
                });
                (screen.map(|screen| screen.refresh_hz).filter(|hz| *hz > 1), exact.map(|mode| mode.refresh_millihz))
            };
            let mut m=Metrics {
                size:[w,h],
                fps:[received.then(||s.src_fps()),decoded.then(||s.dec_fps()),self.fps.get(&self.selected_track).copied()],
                target_fps:if configured>0{configured}else{self.target_fps},
                source_hz,
                source_millihz,
                codec:{
                    let codec=s.codec.lock().unwrap().rsplit('/').next().unwrap_or("").to_uppercase();
                    if codec.is_empty() {
                        String::new()
                    } else {
                        let mut label = format!("{codec} {}",self.stream_color(ctx).label());
                        if self.preferences.video_enhance.any_enabled() {
                            let mut tags: Vec<&'static str> = Vec::new();
                            if let Some(st) = self.textures.get(&self.selected_track).map(|t| t.enhance_status()) {
                                if let Some(sr) = st.sr_label() { tags.push(sr); }
                                if let Some(hdr) = st.auto_hdr_label() { tags.push(hdr); }
                                if let Some(fg) = st.fg_label() { tags.push(fg); }
                            }
                            if let Some(ans) = *s.native_enhance_response.lock().unwrap() {
                                if ans.host_auto_hdr_active && !tags.contains(&"RTX Video HDR") && !tags.contains(&"Auto HDR (ITM)") {
                                    tags.push(if ans.host_vendor_id == uu_core::video_enhance::VENDOR_NVIDIA { "RTX Video HDR" } else { "Host AutoHDR" });
                                }
                                if ans.host_sr_active && tags.is_empty() {
                                    tags.push("Host SR");
                                }
                                if ans.host_frame_gen_active && !tags.contains(&"2× Optical Flow") {
                                    tags.push("Host 2×FG");
                                }
                            }
                            if !tags.is_empty() {
                                label.push_str(" · ");
                                label.push_str(&tags.join(" + "));
                            }
                        }
                        label
                    }
                },
                mode:s.native_quality_current.lock().unwrap().and_then(|v|v.rate_control).map_or_else(String::new,|r|r.label().into()),
                backend:decoder.backend,
                decoder_device:decoder.hardware_device,
                bitrate:received.then(||s.bitrate_kbps.load(Relaxed) as f32/1000.),
                rtt:fresh.then(||[s.rtt_us.load(Relaxed) as f32/1000.,s.rtt_deviation_us.load(Relaxed) as f32/1000.]),
                rtt_distribution:if fresh{s.rtt_distribution_us.lock().unwrap().map(|v|v.map(|n|n as f64/1000.))}else{None},
                loss:network.as_ref().and_then(|v|v.loss_ppm).map(|v|v as f32/10000.),
                unrecovered_loss:received.then(||s.loss_ppm.load(Relaxed) as f32/10000.),
                udp_receive:s.udp_receive_memory(),
                link:if self.hud && self.active_session{s.connection.link.request()}else{None},
                statistics:Default::default(),statistics_coverage:[0.;3],
                continuity_windows:std::array::from_fn(|i|self.textures.get(&self.selected_track).and_then(|t|t.continuity_window(crate::hud_panel::WINDOWS[i]))),
                network:network.clone(),
                process:[host.map(|v|ms(v.capture_us)),host.map(|v|ms(v.encode_us)),decoded.then(||s.decode_ms()),
                    (self.render_samples>0||self.render_ms>0.).then_some(self.render_ms)],
                queues:[host.map(|v|ms(v.send_wait_us)),s.frame_cadence.lock().unwrap().decode_queue_ms.map(|v|v[0] as f32),
                    controller.frames.delivery_wait_ms(self.selected_track)],
                counters:Counters {
                    lost:s.lost.load(Relaxed) as u64,nack:s.nack_requests.load(Relaxed) as u64,rtx:s.rtx_packets.load(Relaxed) as u64,
                    reordered:s.reordered.load(Relaxed) as u64,late:s.late_packets.load(Relaxed) as u64,
                    damaged:s.damaged_frames.load(Relaxed) as u64,errors:s.errors.load(Relaxed) as u64,
                    queue_drops:s.queue_drops.load(Relaxed) as u64,keyframes:s.keyframe_requests.load(Relaxed) as u64,
                    fec_packets:s.fec_packets.load(Relaxed) as u64,fec_recovered:s.fec_recovered.load(Relaxed) as u64,
                    fec_bytes:s.fec_bytes.load(Relaxed) as u64,fec_drops:s.fec_drops.load(Relaxed) as u64,
                    original_received:network_totals.as_ref().map_or(0,|n|n.original_received),
                    original_lost:network_totals.as_ref().map_or(0,|n|n.original_lost),
                    duplicates:network_totals.as_ref().map_or(0,|n|n.duplicates),resyncs:network_totals.as_ref().map_or(0,|n|n.resyncs),
                    recovery:[s.recovery_receive_damage.load(Relaxed) as u64,s.recovery_decode_queue.load(Relaxed) as u64,
                        s.recovery_decoder_error.load(Relaxed) as u64,s.recovery_format_change.load(Relaxed) as u64],
                },
                input_ready:self.input_ready(),
                input_counts:[s.input_messages_sent.load(Relaxed) as u64,s.input_send_errors.load(Relaxed) as u64],
                input_timing:[native.client_input_queue_us.map(ms),native.input.map(|v|ms(v.confirmation_rtt_us)),
                    native.input.map(|v|ms(v.host_queue_us)),native.input.map(|v|ms(v.host_inject_us))],
                waiting_for_keyframe:s.waiting_for_keyframe.load(Relaxed)!=0,
                toggle_hint:format!("{} · Toggle HUD",self.preferences.hotkeys.label(uu_core::hotkeys::Action::Stats)),
                history:Default::default(),
                continuity:self.textures.get(&self.selected_track).and_then(|t|t.continuity()),
                host_video:uu_core::frame_trace::video_latency(s),
                video_e2e:Some(video_e2e),
                input_latency:Some(input_latency),
            };
            if self.hud_cache.history_owner.upgrade().is_none_or(|previous|!std::sync::Arc::ptr_eq(&previous,s)) {
                self.hud_cache.history=Default::default();
                self.hud_cache.statistics=Default::default();
                self.hud_cache.history_owner=std::sync::Arc::downgrade(s);
            }
            (m.statistics,m.statistics_coverage)=self.hud_cache.statistics.record(Instant::now(),[s.native_media_epoch.load(Relaxed),u64::from(self.selected_track)],&m.counters);
            m.history=self.hud_cache.history.record_input(
                [s.native_media_epoch.load(Relaxed),u64::from(self.selected_track),video_e2e.generation],
                [m.video_mean_ms(),m.process[0],m.process[1],m.process[2],m.process[3],m.rtt.map(|v|v[0]/2.),m.queues.iter().copied().collect::<Option<Vec<_>>>().map(|v|v.iter().sum())],
                m.video_uncertainty_ms(),
                input_latency.input_to_frame.map(|v|[v.mean_us as f32/1000.,v.uncertainty_us as f32/1000.]),
            );
            self.hud_cache.metrics=m;
            self.hud_cache.key=None;self.hud_cache.updated=Some(Instant::now());
        }
    }
    pub(super) fn paint_hud(&mut self,ui:&egui::Ui,rect:Rect)->bool {
        if !self.hud {self.hud_cache.hide();return false;}
        if self.controller.is_none(){return false;}
        self.sample_hud(ui.ctx());
        let [w,h]=self.hud_cache.metrics.size;
        let width=(rect.width()-32.).max(1.);
        let key=(self.selected_track,width.to_bits(),ui.ctx().pixels_per_point().to_bits(),w,h,uu_i18n::epoch());
        if self.hud_cache.key!=Some(key) {
            self.hud_cache.layout=Some(Layout::new(ui,&self.hud_cache.metrics,width));self.hud_cache.key=Some(key);
        }
        let owned=if let Some(layout)=&self.hud_cache.layout {
            let appearance=self.preferences.hud_appearance;
            let response=layout.paint(ui,rect,appearance);
            self.hud_cache.hover.show(ui,&response,&self.hud_cache.metrics,rect,appearance)
        }else{false};
        if self.hud_cache.hover.take_clear_requested() {
            // Read current counters at the click, so the next sample measures
            // only activity after Clear. Media counters and live telemetry
            // belong to the engine and are never reset by this local view.
            self.hud_cache.updated=None;self.sample_hud(ui.ctx());
            let epoch=self.controller.as_ref().unwrap().stats.native_media_epoch.load(Relaxed);
            self.hud_cache.clear_history(Instant::now(),[epoch,u64::from(self.selected_track)]);
            for texture in self.textures.values(){texture.clear_continuity();}
            ui.ctx().request_repaint();
        }
        owned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clear_discards_history_but_uses_current_engine_counters_as_the_new_baseline() {
        let now=Instant::now();let mut cache=Cache::default();
        cache.statistics.record(now-std::time::Duration::from_secs(10),[1,0],&Counters{nack:100,..Default::default()});
        cache.metrics.counters.nack=200;
        cache.metrics.history=cache.history.record([1,0,1],[Some(1.);7],None);
        assert!(!cache.metrics.history.is_empty());
        cache.clear_history(now,[1,0]);
        assert!(cache.metrics.history.is_empty());assert!(cache.history.snapshot().is_empty());
        assert_eq!(cache.metrics.counters.nack,200);
        assert_eq!(cache.metrics.statistics.map(|c|c.nack),[0;3]);
        let (counts,coverage)=cache.statistics.record(now+std::time::Duration::from_secs(1),[1,0],&Counters{nack:204,..Default::default()});
        assert_eq!(counts.map(|c|c.nack),[4;3]);assert_eq!(coverage,[1.;3]);
    }
}

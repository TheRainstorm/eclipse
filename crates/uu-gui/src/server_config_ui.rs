//! Shared editor for local and remotely managed host settings.
use eframe::egui;
use uu_core::device_book::{Encoding,RateMode,Sharing};
use uu_core::native::VideoCodec;

pub fn edit(ui:&mut egui::Ui,s:&mut Sharing,section:u8,monitors:&[(String,String)],portal:bool,naming:bool,virtual_limit:bool) {
    if section==0 {
        if naming {device_name(ui,s,true);}
        capture(ui,s,monitors,portal);
        // Display definitions have a fixed catalog budget; old settings are
        // retained for file compatibility but no longer exposed as a control.
        let _=virtual_limit;
    } else if section==1 {
        ui.horizontal_wrapped(|ui| {
            ui.label(uu_i18n::text("允许的编码"));
            for (codec,label) in [(VideoCodec::H264,"H.264"),(VideoCodec::Hevc,"HEVC"),(VideoCodec::Av1,"AV1"),(VideoCodec::Pyrowave,uu_i18n::text("PyroWave（实验性 / SDR）"))] {
                let mut selected=s.allowed_codecs.contains(&codec);
                if crate::theme::switch(ui,&mut selected,label).changed() {if selected{s.allowed_codecs.push(codec);}else{s.allowed_codecs.retain(|c|*c!=codec);}}
            }
        });
        ui.add_space(10.);
        ui.horizontal_wrapped(|ui| {
            ui.label(uu_i18n::text("默认编码"));
            crate::theme::Select::from_id_salt("server-codec").selected_text(match s.codec{None=>uu_i18n::text("自动协商"),Some(VideoCodec::H264)=>"H.264",Some(VideoCodec::Hevc)=>"HEVC",Some(VideoCodec::Av1)=>"AV1",Some(VideoCodec::Pyrowave)=>uu_i18n::text("PyroWave（实验性 / SDR）")}).show_ui(ui,|ui| {
                for (codec,label) in [(None,uu_i18n::text("自动协商")),(Some(VideoCodec::H264),"H.264"),(Some(VideoCodec::Hevc),"HEVC"),(Some(VideoCodec::Av1),"AV1"),(Some(VideoCodec::Pyrowave),uu_i18n::text("PyroWave（实验性 / SDR）"))] {crate::theme::selectable_value(ui,&mut s.codec,codec,label);}
            });
            ui.label(uu_i18n::text("默认码率模式"));
            crate::theme::Select::from_id_salt("server-rate").selected_text(match s.rate_control{RateMode::Cbr=>"CBR",RateMode::Vbr=>"VBR"}).show_ui(ui,|ui|{
                crate::theme::selectable_value(ui,&mut s.rate_control,RateMode::Cbr,"CBR");crate::theme::selectable_value(ui,&mut s.rate_control,RateMode::Vbr,"VBR");
            });
        });
        ui.weak(uu_i18n::text("优先使用客户端明确选择的编码；客户端自动时使用此默认值，双方自动按 AV1 → HEVC → H.264 协商。允许的编码始终限制可选范围。"));
        ui.weak(uu_i18n::text("PyroWave 需客户端明确选择，当前支持 SDR 与 CBR 帧预算，建议使用有线网络；不加入默认自动编码列表。"));
        ui.weak(uu_i18n::text("码率模式默认由主机提供；客户端可为当前串流切换 CBR / VBR，不改写主机配置。VBR 峰值随客户端目标码率调整为两倍。"));
        ui.add_space(10.);
        let label=match s.encoding{Encoding::Auto=>uu_i18n::text("自动"),Encoding::Hardware=>uu_i18n::text("硬件"),Encoding::Intel=>"Intel QSV",Encoding::Nvidia=>uu_i18n::text("NVIDIA 硬件"),Encoding::Amd=>"AMD AMF",Encoding::Software=>uu_i18n::text("软件 H.264")};
        crate::theme::Select::from_id_salt("server-encoding").selected_text(label).show_ui(ui,|ui| {
            for (value,label) in [(Encoding::Auto,uu_i18n::text("自动")),(Encoding::Hardware,uu_i18n::text("硬件")),(Encoding::Intel,"Intel QSV"),(Encoding::Nvidia,uu_i18n::text("NVIDIA 硬件")),(Encoding::Amd,"AMD AMF"),(Encoding::Software,uu_i18n::text("软件 H.264"))] {crate::theme::selectable_value(ui,&mut s.encoding,value,label);}
        });
        ui.add_space(10.);
        ui.weak(uu_i18n::text("编码参数在下次启动服务后生效；默认优先低延迟。提高画质可能增加编码耗时。仅应用实际使用的 GPU 参数。"));
        let tuning=&mut s.encoder_tuning;
        if s.encoding != Encoding::Software {
            optional_slider(ui, "自定义硬件关键帧间隔", &mut tuning.hardware_gop_seconds, 2, 1..=60, " 秒");
            if tuning.hardware_gop_seconds.is_some() {
                ui.weak(uu_i18n::text("较长间隔可减少周期性大帧。丢包恢复仍可立即请求关键帧。"));
            }
        }
        if cfg!(windows) && matches!(s.encoding,Encoding::Auto|Encoding::Hardware|Encoding::Amd) {
            egui::CollapsingHeader::new("AMD AMF").id_salt("amd-tuning").show(ui,|ui| {
                use uu_core::device_book::AmdQuality;
                ui.horizontal(|ui| {
                    ui.label(uu_i18n::text("画质预设"));
                    for (value,label) in [(AmdQuality::Speed,uu_i18n::text("速度")),(AmdQuality::Balanced,uu_i18n::text("均衡")),(AmdQuality::Quality,uu_i18n::text("画质"))] {
                        crate::theme::selectable_value(ui,&mut tuning.amd_quality,value,label);
                    }
                });
                ui.weak(uu_i18n::text("Windows 原生 AMF，保持超低延迟用法与无 B 帧。"));
                optional_slider(ui, "自定义驱动输入队列", &mut tuning.amd_input_queue, 1, 1..=16, " 帧");
                optional_slider(ui, "自定义初始 VBV 缓冲", &mut tuning.amd_vbv_frames, 1, 1..=5, " 帧");
                ui.horizontal_wrapped(|ui| {
                    ui.label(uu_i18n::text("空间自适应量化"));
                    for (value,label) in [(None,"自动"),(Some(true),"启用"),(Some(false),"停用")] {
                        crate::theme::selectable_value(ui,&mut tuning.amd_adaptive_quantization,value,uu_i18n::text(label));
                    }
                });
                ui.weak(uu_i18n::text("输入队列限制驱动可接收的帧数。VBV 控制码流突发，按连接开始时的峰值码率计算。"));
            });
        }
        if matches!(s.encoding,Encoding::Auto|Encoding::Hardware|Encoding::Intel) {
            egui::CollapsingHeader::new("Intel").id_salt("intel-tuning").show(ui,|ui| {
                use uu_core::device_book::LowPower;
                if cfg!(windows) && matches!(s.encoding, Encoding::Auto|Encoding::Hardware) {
                    ui.label("Media Foundation · Windows");
                    ui.add_enabled_ui(!tuning.custom_intel(), |ui| {
                        optional_slider(ui, "自定义画质 / 速度", &mut tuning.intel_mf_quality_vs_speed, 0, 0..=100, "");
                    });
                    ui.weak(uu_i18n::text("0 优先速度，100 优先画质。自动选择 Intel MFT 时可保留 GPU 输入。"));
                    ui.separator();
                }
                ui.label("Quick Sync · oneVPL");
                crate::theme::slider(ui,egui::Slider::new(&mut tuning.intel_target_usage,1..=7).text(uu_i18n::text("Target Usage · 1 画质 / 7 速度")));
                ui.horizontal(|ui| {
                    ui.label(uu_i18n::text("低功耗引擎"));
                    for (value,label) in [(LowPower::Auto,uu_i18n::text("自动")),(LowPower::On,uu_i18n::text("启用")),(LowPower::Off,uu_i18n::text("停用"))] {
                        crate::theme::selectable_value(ui,&mut tuning.intel_low_power,value,label);
                    }
                });
                optional_slider(ui, "自定义初始 VBV 缓冲", &mut tuning.intel_vbv_frames, 3, 1..=5, " 帧");
                if cfg!(windows) {
                    if tuning.intel_vbv_frames.is_some() {
                        ui.weak(uu_i18n::text("Intel AV1 使用 CBR 时，建议关闭自定义 VBV。过小的缓冲会让静止文字逐渐变糊。"));
                    }
                    crate::theme::switch(ui, &mut tuning.intel_gpu_input, uu_i18n::text("优先使用 D3D11 纹理输入"));
                    ui.weak(uu_i18n::text("默认优先在同一块 Intel 显卡上转换和编码 SDR 画面。"));
                }
                ui.weak(uu_i18n::text("更改 oneVPL 参数会在 Intel 上选择该后端。串流诊断中可查看实际输入方式。"));
            });
        }
        if cfg!(windows) && matches!(s.encoding,Encoding::Auto|Encoding::Hardware|Encoding::Nvidia) {
            egui::CollapsingHeader::new("NVIDIA · Windows").id_salt("nvidia-tuning").show(ui,|ui| {
                let mut custom=tuning.nvidia_quality_vs_speed.is_some();
                if crate::theme::switch(ui,&mut custom,uu_i18n::text("自定义画质 / 速度")).changed() {
                    tuning.nvidia_quality_vs_speed=custom.then_some(0);
                }
                if let Some(value)=&mut tuning.nvidia_quality_vs_speed {
                    crate::theme::slider(ui,egui::Slider::new(value,0..=100).text(uu_i18n::text("0 速度 / 100 画质")));
                }
                ui.weak(uu_i18n::text("通过显卡驱动的 Media Foundation 接口设置；驱动须支持并回报该值。"));
            });
        }
    } else {
        crate::theme::switch(ui,&mut s.control,uu_i18n::text("允许已授权设备控制键盘、鼠标和手柄"));
        crate::theme::switch(ui,&mut s.clipboard,uu_i18n::text("允许文本和图片剪贴板同步"));
        ui.weak(uu_i18n::text("每台设备还需获得对应授权；修改主机设置后下次启动生效。"));
    }
}

fn optional_slider(ui: &mut egui::Ui, label: &'static str, value: &mut Option<u8>,
    initial: u8, range: std::ops::RangeInclusive<u8>, suffix: &'static str) {
    ui.horizontal_wrapped(|ui| {
        let mut enabled = value.is_some();
        if crate::theme::switch(ui, &mut enabled, uu_i18n::text(label)).changed() {
            *value = enabled.then_some(initial);
        }
        if let Some(value) = value {
            crate::theme::slider(ui, egui::Slider::new(value, range).suffix(uu_i18n::text(suffix)));
        }
    });
}

pub fn device_name(ui:&mut egui::Ui,s:&mut Sharing,enabled:bool) {
    ui.horizontal(|ui|{ui.label(uu_i18n::text("设备名称"));ui.add_enabled(enabled,crate::theme::Input::new(&mut s.name).char_limit(64));});
}
pub fn capture(ui:&mut egui::Ui,s:&mut Sharing,monitors:&[(String,String)],portal:bool) {
        ui.add_space(8.);
        ui.label(uu_i18n::text("初始显示器"));
        let default_label=if portal {uu_i18n::text("系统选择")} else {uu_i18n::text("主显示器")};
        crate::theme::Select::from_id_salt("server-monitor").selected_text(if s.monitor.is_empty()||s.monitor==uu_core::native_displays::ALL_MONITORS{default_label}else{&s.monitor}).show_ui(ui,|ui| {
            crate::theme::selectable_value(ui,&mut s.monitor,String::new(),default_label);
            for (name,label) in monitors {crate::theme::selectable_value(ui,&mut s.monitor,name.clone(),label);}
        });
        if portal {ui.weak(uu_i18n::text("屏幕选择由主机系统授权，远程重选仍需主机确认。"));}
        else {ui.weak(uu_i18n::text("连接后可在客户端切换显示器。"));}
        ui.add_space(10.);crate::theme::switch(ui,&mut s.audio,uu_i18n::text("传输系统声音"));
        ui.add_enabled_ui(s.audio,|ui|{crate::theme::switch(ui,&mut s.mute_host_audio,uu_i18n::text("串流时静音主机扬声器"));});
        ui.weak(uu_i18n::text("默认保留主机扬声器播放。启用后控制端仍可收听，最后一路声音串流结束后恢复；手动调整主机声音时以手动操作为准。"));
        ui.weak(uu_i18n::text("帧率、输出尺寸和码率由各客户端调整。"));

}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(virtual_limit: bool) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut sharing = Sharing::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900., 900.),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    edit(ui, &mut sharing, 0, &[], false, true, virtual_limit);
                });
            },
        );
        fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().into()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, texts);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for shape in output.shapes {
            collect(&shape.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn audio_video_never_exposes_a_configurable_display_budget() {
        assert!(!texts(false).iter().any(|text| text == "虚拟显示器上限"));
        assert!(!texts(true).iter().any(|text| text == "虚拟显示器上限"));
    }
}

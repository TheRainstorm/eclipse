//! Render an archived session as a self-contained, movable HTML document.
use super::{MediaPath, Metric, MetricSummary, Report, Role, Sample};
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fmt::Write;
use uu_i18n::text;

const STYLE: &str = include_str!("report/style.css");
const SCRIPT: &str = include_str!("report/charts.js");

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn label(metric: Metric) -> (&'static str, &'static str) {
    use Metric::*;
    let (name, unit) = match metric {
        CapturedFps => ("采集帧率", "FPS"),
        SentFps => ("发送帧率", "FPS"),
        SendBitrateMbps => ("发送码率", "Mbps"),
        ReceivedFps => ("接收帧率", "FPS"),
        DecodedFps => ("解码帧率", "FPS"),
        PresentedFps => ("应用画面提交帧率", "FPS"),
        BitrateMbps => ("接收码率", "Mbps"),
        RttMs => ("网络往返延迟", "ms"),
        JitterMs => ("往返时延偏差", "ms"),
        LossPercent => ("恢复前丢包率", "%"),
        VideoLatencyMs => ("同帧视频延迟估计", "ms"),
        CaptureMs => ("采集耗时", "ms"),
        EncodeMs => ("编码耗时", "ms"),
        DecodeMs => ("解码耗时", "ms"),
        RenderMs => ("渲染准备与提交", "ms"),
        SendQueueMs => ("发送排队", "ms"),
        DecodeQueueMs => ("解码排队", "ms"),
        PresentQueueMs => ("画面交付排队", "ms"),
    };
    (text(name), unit)
}

fn number(v: f64) -> String {
    if !v.is_finite() || v < 0. {
        return "—".into();
    }
    if v > 0. && v < 0.0001 {
        return format!("{v:.2e}");
    }
    let value = if v > 0. && v < 0.01 {
        format!("{v:.4}")
    } else {
        format!("{v:.2}")
    };
    value.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn clock(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn stat(report: &Report, metric: Metric) -> Option<&MetricSummary> {
    let s = &report.summary[metric.index()];
    (s.count > 0 && s.mean.is_finite() && s.mean >= 0. && s.min.is_finite() && s.max.is_finite())
        .then_some(s)
}

fn groups(role: Role) -> Vec<(&'static str, &'static [Metric])> {
    use Metric::*;
    if role == Role::Host {
        vec![
            ("采集与编码", &[CaptureMs, EncodeMs]),
            ("队列耗时", &[SendQueueMs]),
            ("帧率", &[CapturedFps, SentFps]),
            ("码率", &[SendBitrateMbps]),
            ("网络时延", &[RttMs]),
        ]
    } else {
        vec![
            ("处理耗时", &[CaptureMs, EncodeMs, DecodeMs, RenderMs]),
            ("队列耗时", &[SendQueueMs, DecodeQueueMs, PresentQueueMs]),
            ("帧率", &[ReceivedFps, DecodedFps, PresentedFps]),
            ("网络时延", &[RttMs, JitterMs]),
            ("码率", &[BitrateMbps]),
            ("丢包", &[LossPercent]),
            ("视频延迟", &[VideoLatencyMs]),
        ]
    }
}

fn measured(sample: &Sample, metric: Metric) -> Option<f32> {
    sample.values[metric.index()].filter(|v| v.is_finite() && *v >= 0.)
}

#[derive(Default, Clone, Copy)]
struct Run {
    start: u64,
    end: u64,
    count: usize,
    peak: f32,
}

// Only consecutive samples support a time-local finding. The viewer samples
// about once a second, the host about once every five seconds.
fn longest(report: &Report, reading: impl Fn(&Sample) -> Option<f32>) -> Option<Run> {
    if report.samples_seen != report.samples.len() as u64 {
        return None;
    }
    let max_gap_ms = if report.role == Role::Host {
        7_500
    } else {
        1_500
    };
    let mut previous = None;
    let mut run = Run::default();
    let mut best = Run::default();
    for sample in &report.samples {
        let continuous = previous.is_some_and(|(segment, ms)| {
            segment == sample.segment
                && sample.elapsed_ms > ms
                && sample.elapsed_ms - ms <= max_gap_ms
        });
        if !continuous {
            run = Run::default();
        }
        if let Some(value) = reading(sample) {
            if run.count == 0 {
                run.start = sample.elapsed_ms;
            }
            run.end = sample.elapsed_ms;
            run.count += 1;
            run.peak = run.peak.max(value);
            if run.count > best.count || (run.count == best.count && run.peak > best.peak) {
                best = run;
            }
        } else {
            run = Run::default();
        }
        previous = Some((sample.segment, sample.elapsed_ms));
    }
    (best.count >= 3).then_some(best)
}

fn findings(report: &Report) -> Vec<String> {
    use Metric::*;
    let mut list = Vec::new();
    let host = report.role == Role::Host;
    if let Some(target) = report
        .target_fps
        .filter(|f| *f > 0 && !report.multiple_target_fps)
    {
        let budget = 1000. / target as f32;
        let stages: &[Metric] = if host {
            &[SendQueueMs, EncodeMs, CaptureMs]
        } else {
            &[DecodeQueueMs, DecodeMs, PresentQueueMs]
        };
        for &metric in stages {
            if let Some(run) = longest(report, |s| measured(s, metric).filter(|v| *v >= budget)) {
                list.push(uu_i18n::format!(
                    "{} 至 {} 连续 {} 个采样中，{}达到目标帧预算 {} ms，最高 {} ms。",
                    clock(run.start),
                    clock(run.end),
                    run.count,
                    label(metric).0,
                    number(budget as f64),
                    number(run.peak as f64)
                ));
                break;
            }
        }
    }
    if list.is_empty() {
        let pairs: &[(Metric, Metric)] = if host {
            &[(CapturedFps, SentFps)]
        } else {
            &[(ReceivedFps, DecodedFps), (DecodedFps, PresentedFps)]
        };
        for &(from, to) in pairs {
            if let Some(run) = longest(report, |s| {
                let a = measured(s, from)?;
                let b = measured(s, to)?;
                let gap = a - b;
                (gap >= 3. && gap >= 0.1 * a).then_some(gap)
            }) {
                list.push(uu_i18n::format!(
                    "{} 至 {} 连续 {} 个采样中，{}低于{}，最大差值为 {} FPS。",
                    clock(run.start),
                    clock(run.end),
                    run.count,
                    label(to).0,
                    label(from).0,
                    number(run.peak as f64)
                ));
                break;
            }
        }
    }
    if let Some(s) = stat(report, LossPercent).filter(|s| s.max > 0.) {
        list.push(uu_i18n::format!(
            "恢复前丢包率最高为 {}%，共有 {} 个有效网络采样。",
            number(s.max as f64),
            s.count
        ));
    }
    if list.len() < 2 {
        if let Some(s) = stat(report, RttMs)
            .filter(|s| s.max as f64 > 2. * s.mean && s.max as f64 - s.mean >= 10.)
        {
            list.push(uu_i18n::format!(
                "网络往返延迟平均为 {} ms，最高 {} ms，覆盖 {} 个采样。",
                number(s.mean),
                number(s.max as f64),
                s.count
            ));
        }
    }
    if list.is_empty() {
        let primary = if host { EncodeMs } else { PresentedFps };
        if let Some(s) = stat(report, primary) {
            let (name, unit) = label(primary);
            list.push(uu_i18n::format!(
                "{}的观测范围为 {} 至 {} {}，共 {} 个有效采样。",
                name,
                number(s.min as f64),
                number(s.max as f64),
                unit,
                s.count
            ));
        }
    }
    list
}

fn overview(out: &mut String, report: &Report) {
    use Metric::*;
    let cards: &[Metric] = if report.role == Role::Host {
        &[SentFps, SendBitrateMbps, EncodeMs, SendQueueMs]
    } else {
        &[PresentedFps, BitrateMbps, RttMs, DecodeMs]
    };
    out.push_str("<div class=summary>");
    for &metric in cards {
        let (name, unit) = label(metric);
        let value = stat(report, metric).map_or_else(|| "—".to_owned(), |stat| number(stat.mean));
        let _=write!(out,"<div class=metric><h2>{}</h2><strong>{value}</strong><span class=unit>{unit}</span></div>",uu_i18n::format!("平均{}",name));
    }
    out.push_str("</div>");
}

fn metadata(out: &mut String, report: &Report) {
    let mut values = Vec::new();
    if let Some([w, h]) = report.resolution {
        values.push((text("画面分辨率"), format!("{w} × {h}")));
    }
    if let Some(fps) = report.target_fps {
        values.push((
            text(if report.multiple_target_fps {
                "末次目标帧率"
            } else {
                "目标帧率"
            }),
            format!("{fps} FPS"),
        ));
    }
    if let Some(codec) = &report.codec {
        values.push((text("视频编码"), escape(codec)));
    }
    if let Some(encoder) = &report.encoder {
        values.push((text("编码器"), escape(encoder)));
    }
    if let Some(decoder) = &report.decoder {
        values.push((text("解码器"), escape(decoder)));
    }
    if let Some(device) = &report.decoder_device {
        values.push((text("解码设备"), escape(device)));
    }
    if values.is_empty() {
        return;
    }
    out.push_str("<dl class=specs>");
    for (key, value) in values {
        let _ = write!(out, "<div><dt>{key}</dt><dd>{value}</dd></div>");
    }
    out.push_str("</dl>");
}

fn statistics(out: &mut String, report: &Report, groups: &[(&str, &[Metric])]) {
    let _ = write!(
        out,
        "<details class='panel detail'><summary>{}</summary><div class=scroll><table><thead><tr>",
        text("指标统计")
    );
    for key in ["指标", "平均值", "最低值", "最高值", "有效采样"] {
        let _ = write!(out, "<th scope=col>{}</th>", text(key));
    }
    out.push_str("</tr></thead><tbody>");
    for metric in Metric::ALL {
        if !groups
            .iter()
            .any(|(_, group)| group.iter().any(|m| m.index() == metric.index()))
            && stat(report, metric).is_none()
        {
            continue;
        }
        let (name, unit) = label(metric);
        let _ = write!(
            out,
            "<tr><th scope=row>{name} <span class=key>({unit})</span></th>"
        );
        match stat(report, metric) {
            Some(s) => {
                let _ = write!(
                    out,
                    "<td>{}</td><td>{}</td><td>{}</td><td>{}</td>",
                    number(s.mean),
                    number(s.min as f64),
                    number(s.max as f64),
                    s.count
                );
            }
            None => out.push_str("<td>—</td><td>—</td><td>—</td><td>0</td>"),
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div></details>");
}

pub fn html(report: &Report) -> String {
    let lang = if uu_i18n::is_english() { "en" } else { "zh-CN" };
    let name = escape(&report.device_name);
    let role = text(if report.role == Role::Host {
        "被控端记录"
    } else {
        "控制端记录"
    });
    let heading = text("串流性能报告");
    let script_hash =
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(SCRIPT.as_bytes()));
    let mut out = format!(
        r#"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'sha256-{script_hash}'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"><title>{name} · {heading} · Eclipse</title><style>{STYLE}</style></head><body><header class=bar><span class=logo aria-hidden=true></span><span class=bar-name>Eclipse</span><span class=kind>{heading}</span></header><main><div class=hero><div><h1>{name}</h1><p class=meta><span>{role}</span>"#
    );
    if let Some(screen) = report.screen.as_deref() {
        let _ = write!(out, "<span>{}</span>", escape(screen));
    }
    if let Some(path) = report.path {
        let path = text(match path {
            MediaPath::Direct => "直连",
            MediaPath::Relay => "中继",
        });
        let _ = write!(out, "<span class=path>{path}</span>");
    }
    let _=write!(out,"<time data-epoch='{}'>{} (Unix ms)</time></p></div><div class=duration><small>{}</small><strong>{}</strong></div></div>",
        report.started_at_ms,report.started_at_ms,text("串流时长"),clock(report.duration_ms));
    metadata(&mut out, report);
    overview(&mut out, report);
    let findings = findings(report);
    if !findings.is_empty() {
        let _ = write!(
            out,
            "<section class='panel insight'><h2>{}</h2><ul>",
            text("观测摘要")
        );
        for finding in findings {
            let _ = write!(out, "<li>{}</li>", escape(&finding));
        }
        out.push_str("</ul></section>");
    }
    let groups = groups(report.role);
    let _=write!(out,"<section class=panel><div class=plot-head><h2>{}</h2><span class=muted>{}</span></div><div id=tabs class=tabs role=group aria-label='{}'>",
        text("性能曲线"),uu_i18n::format!("{} 次采样 · {} 个曲线点",report.samples_seen,report.samples.len()),text("曲线指标"));
    for (name, _) in &groups {
        let _ = write!(out, "<button type=button>{}</button>", text(name));
    }
    let _=write!(out,"</div><span id=chart-unit class=key></span><svg id=graph class=graph role=img aria-label='{}'></svg><p class=no-data id=missing hidden>{}</p><div class=inspect id=inspect aria-live=polite></div><input class=scrub id=scrub type=range min=0 value=0 aria-label='{}'><noscript><p>{}</p></noscript></section>",
        text("随串流时间变化的观测指标"),text("这个时段没有此指标的有效采样。"),text("选择曲线采样时间"),text("启用 JavaScript 可查看时间曲线，也可以展开指标统计。"));
    let _ = write!(
        out,
        "<p class='timeline-note muted'>{}",
        text("曲线空白表示缺测。均值和极值使用全部有效采样。")
    );
    if report.role == Role::Host {
        let _ = write!(
            out,
            " {}",
            text("采集帧率、发送帧率和发送码率按各自的有效观测时长加权平均。")
        );
    }
    out.push_str("</p>");
    statistics(&mut out, report, &groups);
    let metrics: Vec<_> = Metric::ALL.into_iter().map(label).collect();
    let groups: Vec<Vec<usize>> = groups
        .iter()
        .map(|(_, metrics)| metrics.iter().map(|m| m.index()).collect())
        .collect();
    let samples: Vec<_> = report
        .samples
        .iter()
        .map(|s| (s.elapsed_ms, s.segment, &s.values, s.break_before))
        .collect();
    let data =
        json!({"duration":report.duration_ms,"groups":groups,"metrics":metrics,"samples":samples})
            .to_string()
            .replace('<', "\\u003c");
    let _=write!(out,"</main><script type=application/json id=observations>{data}</script><script>{SCRIPT}</script></body></html>");
    out
}

#[cfg(test)]
mod tests {
    use super::super::{Recording, METRIC_COUNT};
    use super::*;
    use uuid::Uuid;
    fn fixture(role: Role, name: &str) -> Report {
        use Metric::*;
        let start = 1_766_000_000_000;
        let mut recording = Recording::with_id(role, Uuid::nil(), name.into(), start);
        recording.report.resolution = Some([2560, 1440]);
        recording.report.target_fps = Some(60);
        recording.report.path = Some(MediaPath::Direct);
        recording.report.codec = Some("AV1".into());
        recording.report.screen = Some("Display 1".into());
        if role == Role::Host {
            recording.report.encoder = Some("NVENC".into());
        } else {
            recording.report.decoder = Some("D3D11VA".into());
            recording.report.decoder_device = Some("GeForce RTX 3050".into());
        }
        for t in 0..=120 {
            if (52..70).contains(&t) || (role == Role::Host && t % 5 != 0) {
                continue;
            }
            let wave = (t as f32 * 0.41).sin();
            let busy = (76..94).contains(&t);
            let load = if busy { 15. + wave * 5. } else { 0. };
            let mut values = [None; METRIC_COUNT];
            let mut put = |metric: Metric, value| values[metric.index()] = Some(value);
            put(CaptureMs, 1.85 + wave * 0.32);
            put(EncodeMs, 4.7 + wave * 1.2);
            put(SendQueueMs, 0.6 + wave * 0.25);
            put(RttMs, 14. + wave * 2.1);
            if role == Role::Viewer {
                put(ReceivedFps, 59.8 + wave * 0.2);
                put(DecodedFps, 59.1 + wave * 0.8 - load);
                put(PresentedFps, 58.5 + wave * 1.3 - load);
                put(BitrateMbps, 19.4 + 3.0 * wave);
                put(DecodeMs, 4.6 + load + 0.5 * wave);
                put(RenderMs, 2.2 + wave * 0.9);
                put(DecodeQueueMs, 0.5 + load * 1.5 + 0.2 * wave);
                put(PresentQueueMs, 1.1 + 0.25 * wave);
                put(JitterMs, 1.5 + wave * 0.3);
                put(LossPercent, if t == 86 { 0.25 } else { 0. });
                if t % 11 != 0 {
                    put(VideoLatencyMs, 22. + wave * 3. + 2. * load);
                }
            } else {
                put(CapturedFps, 60.);
                put(SentFps, 59.8 + wave * 0.2);
                put(SendBitrateMbps, 20. + wave * 2.);
            }
            recording.record(t * 1000, [0, 0, 0], values);
        }
        recording.finish(120_000, start + 120_000)
    }

    #[test]
    fn html_escapes_device_screen_and_codec_without_leaking_active_markup() {
        let attack = "</script><img src=x onerror=alert(1)>&\"'";
        let mut report = fixture(Role::Viewer, attack);
        report.codec = Some(attack.into());
        report.screen = Some(attack.into());
        let html = html(&report);
        assert!(!html.contains(attack));
        assert!(!html.contains("<img"));
        assert!(html.matches("&lt;/script&gt;&lt;img src=x").count() >= 3);
        assert!(html.contains("default-src 'none'"));
        assert!(!html.contains("src=\"https:") && !html.contains("href=\"https:"));
    }

    #[test]
    fn gaps_missing_and_real_zeroes_remain_distinct_in_chart_and_statistics() {
        assert_eq!(number(0.0001), "0.0001");
        let mut recording = Recording::new("Generated".into(), 1_000);
        for (time, value) in [(0, Some(0.)), (1_000, None), (8_000, Some(7.))] {
            let mut values = [None; METRIC_COUNT];
            values[Metric::RttMs.index()] = value;
            recording.record(time, [0, 0, 0], values);
        }
        let html = uu_i18n::with_language(uu_i18n::Language::English, || {
            html(&recording.finish(8_500, 9_500))
        });
        let data = html
            .split("<script type=application/json id=observations>")
            .nth(1)
            .unwrap()
            .split("</script>")
            .next()
            .unwrap();
        let data: serde_json::Value = serde_json::from_str(data).unwrap();
        let i = Metric::RttMs.index();
        assert_eq!(data["samples"][0][2][i], 0.);
        assert!(data["samples"][1][2][i].is_null());
        assert_ne!(data["samples"][1][1], data["samples"][2][1]);
        assert!(html.contains(">3.5</td><td>0</td><td>7</td><td>2</td>"));
        assert!(html.contains(">—</td><td>—</td><td>—</td><td>0</td>"));
    }

    #[test]
    fn roles_report_directions_and_sparse_samples_do_not_support_sustained_claims() {
        uu_i18n::with_language(uu_i18n::Language::English, || {
            let mut viewer = fixture(Role::Viewer, "Viewer fixture");
            let html_viewer = html(&viewer);
            assert!(
                html_viewer.contains("Viewer observation")
                    && html_viewer.contains("consecutive samples")
            );
            viewer.samples.retain(|s| s.elapsed_ms % 10_000 == 0);
            assert!(!findings(&viewer)
                .iter()
                .any(|line| line.contains("consecutive")));
            let host = html(&fixture(Role::Host, "Host fixture"));
            assert!(
                host.contains("Host observation") && host.contains("<th scope=row>Send bitrate")
            );
            assert!(
                !host.contains("<th scope=row>Decode time")
                    && !host.contains("Average App frame submission rate")
            );
        });
    }

    fn compacted_fixture() -> Report {
        use Metric::*;
        let mut recording = Recording::new("Generated".into(), 0);
        for t in 0..=2048 {
            recording.track_target_fps(if t < 2000 { 30 } else { 60 });
            let mut values = [None; METRIC_COUNT];
            values[RttMs.index()] = (t != 1001).then_some(14.);
            values[JitterMs.index()] = Some(1.);
            values[DecodeMs.index()] = Some(if t < 2000 { 25. } else { 5. });
            recording.record(t * 1000, [1; 3], values);
        }
        recording.finish(2_048_000, 2_048_000)
    }

    #[test]
    fn one_missing_metric_survives_decimation_and_changed_targets_do_not_relabel_old_frames() {
        let report = compacted_fixture();
        let document = uu_i18n::with_language(uu_i18n::Language::English, || html(&report));
        assert!(document.contains("Last target frame rate"));
        assert!(!document.contains("target frame budget"));
        let data = document
            .split("<script type=application/json id=observations>")
            .nth(1)
            .unwrap()
            .split("</script>")
            .next()
            .unwrap();
        let data: serde_json::Value = serde_json::from_str(data).unwrap();
        let samples = data["samples"].as_array().unwrap();
        assert!(!samples.iter().any(|point| point[0] == 1001_000u64));
        let after = samples
            .iter()
            .find(|point| point[0] == 1002_000u64)
            .unwrap();
        let mask = after[3].as_u64().unwrap();
        assert_ne!(mask & (1 << Metric::RttMs.index()), 0);
        assert_eq!(mask & (1 << Metric::DecodeMs.index()), 0);

        let mut uncompressed = fixture(Role::Viewer, "Generated");
        uncompressed.multiple_target_fps = true;
        uu_i18n::with_language(uu_i18n::Language::English, || {
            assert!(findings(&uncompressed)
                .iter()
                .all(|line| !line.contains("target frame budget")));
        });
    }

    #[test]
    #[ignore = "write generated reports for an explicit offline browser preview"]
    fn generated_report_preview() {
        let dir = std::path::PathBuf::from(
            std::env::var_os("ECLIPSE_REPORT_PREVIEW_DIR").expect("explicit preview directory"),
        );
        let html_sparse =
            uu_i18n::with_language(uu_i18n::Language::English, || html(&compacted_fixture()));
        std::io::Write::write_all(
            &mut std::fs::File::create_new(dir.join("compacted.html")).unwrap(),
            html_sparse.as_bytes(),
        )
        .unwrap();
        for (lang, file, name, role) in [
            (
                uu_i18n::Language::Chinese,
                "viewer.html",
                "工作室主机",
                Role::Viewer,
            ),
            (
                uu_i18n::Language::English,
                "host.html",
                "Studio workstation",
                Role::Host,
            ),
        ] {
            let body = uu_i18n::with_language(lang, || html(&fixture(role, name)));
            let mut f = std::fs::File::create_new(dir.join(file)).unwrap();
            std::io::Write::write_all(&mut f, body.as_bytes()).unwrap();
        }
    }
}

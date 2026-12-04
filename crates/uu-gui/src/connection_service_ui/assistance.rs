//! Show the live local assistance password only while its server panel is open.
use super::{account::runtime, received};
use crate::theme;
use eframe::egui;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use uu_core::{device_book::Store, internet::account_client::{self, AssistanceLifetime}, Config};
use uu_i18n::text;
use zeroize::Zeroizing;

struct Status {
    device: String,
    short_device: Option<String>,
    password: Option<Zeroizing<String>>,
    busy: bool,
    lifetime: Option<AssistanceLifetime>,
    remaining_seconds: Option<u32>,
}

#[derive(Default)]
pub(super) struct Assistance {
    address: String,
    pending: Option<mpsc::Receiver<Result<Status, String>>>,
    refreshed: Option<Instant>,
    status: Option<Status>,
    lifetime: Option<AssistanceLifetime>,
    error: String,
}
impl Assistance {
    pub(super) fn hide_if(&mut self, address: &str) {
        if self.address == address {
            *self = Self::default();
        }
    }

    fn query(&mut self, ctx: &egui::Context, config: &Config, rotate: bool) {
        let config = config.clone();
        let address = self.address.clone();
        let ctx = ctx.clone();
        let (send, result) = mpsc::channel();
        let legacy = self.status.as_ref().is_some_and(|s| s.lifetime.is_none());
        let compact = self.status.as_ref().is_some_and(|s| s.short_device.is_some());
        let probe = self.status.is_none() && !rotate;
        let issue = rotate.then(|| self.lifetime.unwrap_or(AssistanceLifetime::DEFAULT));
        std::thread::spawn(move || {
            let fetch = || -> anyhow::Result<Status> {
                let service = Store::open(config.at("device-trust"))?
                    .read()?
                    .services
                    .into_iter()
                    .find(|s| s.address == address)
                    .ok_or_else(|| anyhow::anyhow!("{}", text("找不到本机的账号网络凭据")))?;
                let current = runtime()?.block_on(async {
                    if legacy {
                        return account_client::assist(&service, rotate).await;
                    }
                    if compact {
                        return account_client::assist_status_compact(&service, issue).await;
                    }
                    if probe {
                        // Older servers close on an unknown status request. Probe
                        // only, and never replay a password rotation on error.
                        if let Ok(result) = account_client::assist_status_compact(&service, None).await {
                            return Ok(result);
                        }
                    }
                    match account_client::assist_status(&service, issue).await {
                        Err(error) if probe => account_client::assist(&service, false).await.or(Err(error)),
                        result => result,
                    }
                })?;
                Ok(Status {
                    device: current.device,
                    short_device: current.short_device,
                    password: current.password.map(Zeroizing::new),
                    busy: current.busy,
                    lifetime: current.lifetime,
                    remaining_seconds: current.remaining_seconds,
                })
            };
            let _ = send.send(fetch().map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        if rotate {
            self.status = None;
        }
        self.pending = Some(result);
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, config: Option<&Config>, address: &str) {
        let expanded = self.address == address;
        if ui
            .button(text(if expanded {
                "收起本机协助信息"
            } else {
                "本机远程协助"
            }))
            .clicked()
        {
            *self = Self::default();
            if !expanded {
                self.address = address.into();
            }
        }
        if self.address != address {
            return;
        }
        if let Some(reply) = received(&self.pending) {
            self.pending = None;
            self.refreshed = Some(Instant::now());
            match reply.and_then(|r| r) {
                Ok(result) => {
                    if self.lifetime.is_none() {
                        self.lifetime = result.lifetime;
                    }
                    self.status = Some(result);
                    self.error.clear();
                }
                Err(error) => {
                    self.status = None;
                    self.error = error;
                }
            }
        }
        let mut rotate = false;
        if let Some(status) = &self.status {
            let id = status.short_device.as_deref().unwrap_or(&status.device);
            ui.horizontal_wrapped(|ui| {
                ui.label(text("本机协助 ID"));
                ui.monospace(id);
                if ui.button(text("复制 ID")).clicked() {
                    ui.ctx().copy_text(id.to_owned());
                }
            });
            if status.short_device.is_some() {
                ui.collapsing(text("完整设备 ID"), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&status.device).monospace()).wrap());
                    if ui.button(text("复制完整 ID")).clicked() { ui.ctx().copy_text(status.device.clone()); }
                });
            }
            if status.busy {
                ui.label(text(if matches!(status.lifetime, Some(AssistanceLifetime::Timed { .. })) {
                    "正在远程协助，密码仍按原期限有效。"
                } else {
                    "正在远程协助，结束后会生成新密码。"
                }));
            } else {
                let remaining = status.remaining_seconds.map(|seconds| {
                    let elapsed = self.refreshed.map_or(0, |t| t.elapsed().as_secs());
                    u64::from(seconds).saturating_sub(elapsed)
                });
                if let Some(lifetime) = status.lifetime {
                    let selected = self.lifetime.get_or_insert(lifetime);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(text("新密码有效期"));
                        theme::Select::from_id_salt("assistance-lifetime")
                            .selected_text(lifetime_label(*selected))
                            .show_ui(ui, |ui| {
                                for seconds in [3600, 1800, 900, 300, 60] {
                                    let mode = AssistanceLifetime::Timed { seconds };
                                    theme::selectable_value(ui, selected, mode, lifetime_label(mode));
                                }
                                theme::selectable_value(ui, selected, AssistanceLifetime::Once,
                                    lifetime_label(AssistanceLifetime::Once));
                            });
                        rotate = ui.add_enabled(self.pending.is_none(),
                            theme::secondary_button(text("更换临时密码"))).clicked();
                    });
                }
                if let Some(password) = status.password.as_ref().filter(|_| remaining != Some(0)) {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(text("临时密码"));
                        ui.monospace(password.as_str());
                        if ui.button(text("复制密码")).clicked() {
                            ui.ctx().copy_text(password.to_string());
                        }
                        if let Some(seconds) = remaining {
                            let clock = format!("{}:{:02}", seconds / 60, seconds % 60);
                            ui.weak(uu_i18n::format!("剩余 {}", clock));
                        } else if status.lifetime.is_none() {
                            rotate = ui.add_enabled(self.pending.is_none(),
                                theme::secondary_button(text("更换临时密码"))).clicked();
                        } else {
                            ui.weak(text("一次性"));
                        }
                    });
                } else {
                    ui.weak(text(if remaining == Some(0) {
                        "协助密码已到期，请生成新密码。"
                    } else {
                        "临时密码暂不可用，请确认本机共享在线。"
                    }));
                }
            }
        }
        if !self.error.is_empty() {
            ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
        }
        if self.status.is_none() && self.pending.is_some() {
            ui.spinner();
        }
        let delay = Duration::from_secs(3);
        if let Some(config) = config {
            if self.pending.is_none()
                && (rotate || self.refreshed.is_none_or(|t| t.elapsed() >= delay))
            {
                self.query(ui.ctx(), config, rotate);
            }
            ui.ctx().request_repaint_after(delay);
        }
    }
}

fn lifetime_label(mode: AssistanceLifetime) -> String {
    match mode {
        AssistanceLifetime::Once => text("一次性").into(),
        AssistanceLifetime::Timed { seconds: 3600 } => text("1 小时").into(),
        AssistanceLifetime::Timed { seconds } => uu_i18n::format!("{} 分钟", seconds / 60),
    }
}

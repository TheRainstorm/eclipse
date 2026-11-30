//! Shared enrollment and online-device controls for foreground and installed hosts.
mod account;
mod account_network;
mod assistance;
mod directory;
mod enrollment;
mod servers;
mod labels;
pub(crate) mod removal;
pub(crate) mod device_picker;
pub(crate) mod endpoint;
pub(crate) mod community;
#[cfg(any(windows, test))]
mod pending;
pub(crate) use directory::Directory;
pub(crate) use enrollment::Join;
pub(crate) use servers::{Server, ServerAction, Servers};
pub(crate) use labels::{address_key, display_name, route_name, load_names, Labels, Names};
use std::sync::mpsc;

pub(crate) fn received<T>(job: &Option<mpsc::Receiver<T>>) -> Option<Result<T, String>> {
    match job.as_ref()?.try_recv() {
        Ok(value) => Some(Ok(value)),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(uu_i18n::text(
            "后台操作未返回结果，请刷新确认状态。",
        )
        .into())),
    }
}

const SKIP_CERTIFICATE: &str = "不校验服务器证书";
const CERTIFICATE_RISK: &str = "冒充此服务器的人可能获取你的账号密码和设备凭据。";

fn certificate_choice(ui: &mut eframe::egui::Ui, skip: &mut bool) {
    ui.checkbox(skip, uu_i18n::text(SKIP_CERTIFICATE));
    if *skip {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger, uu_i18n::text(CERTIFICATE_RISK));
    }
}

fn certificate_status(ui: &mut eframe::egui::Ui, skip: bool) {
    ui.weak(uu_i18n::text(if skip { SKIP_CERTIFICATE } else { "校验服务器证书" }))
        .on_hover_text(uu_i18n::text("重新加入此服务器可更改证书校验设置。"));
}

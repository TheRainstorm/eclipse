//! Shared enrollment and online-device controls for foreground and installed hosts.
mod account;
mod remembered_login;
mod account_network;
mod assistance;
mod browser_link;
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
const RUNTIME_CERTIFICATE: &str = "不校验服务器证书（本次运行）";
const CERTIFICATE_RISK: &str = "冒充此服务器的人可能获取你的账号密码和设备凭据。";

fn certificate_choice(ui: &mut eframe::egui::Ui, skip: &mut bool) {
    ui.checkbox(skip, uu_i18n::text(SKIP_CERTIFICATE))
        .on_hover_text(uu_i18n::text("仅用于当前账号登录窗口的后续请求，不保存证书校验选择。"));
    if *skip {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger, uu_i18n::text(CERTIFICATE_RISK));
    }
}

fn runtime_certificate_choice(ui: &mut eframe::egui::Ui, skip: &mut bool, enabled: bool) -> bool {
    let changed = ui.add_enabled_ui(enabled, |ui| ui.checkbox(skip, uu_i18n::text(RUNTIME_CERTIFICATE)))
        .inner.on_hover_text(uu_i18n::text("仅影响后续实际设备连接；本机共享入口将在已有会话结束后按新策略重新上线。"))
        .changed();
    if *skip {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger,
            uu_i18n::text("此服务器的后续信令连接不会验证服务器身份。"));
    }
    changed
}

/// Account password edits must not keep an undo/redo copy in egui's
/// longer-lived widget state after the dialog changes identity or closes.
fn clear_password_history(response: &eframe::egui::Response) {
    use eframe::egui::TextEdit;
    if let Some(mut state) = TextEdit::load_state(&response.ctx, response.id) {
        state.clear_undoer();
        TextEdit::store_state(&response.ctx, response.id, state);
    }
}

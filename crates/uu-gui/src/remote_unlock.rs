//! Automatic and one-click Windows lock-screen password entry for paired devices.
//!
//! Reads the saved password from the OS credential vault on a background thread
//! and types it over the authenticated native control channel using Unicode text
//! injection (`KEYEVENTF_UNICODE` on the remote Winlogon desktop), immune to
//! Caps Lock, IME, and keyboard layout differences.
use crate::device_login_secret::{self, UnlockPrefs};
use eframe::egui;
use std::{
    sync::{
        atomic::Ordering,
        mpsc, Arc,
    },
    time::Duration,
};
use uu_core::{
    capabilities::Capability,
    controller::ControllerHandle,
    media::MediaStats,
    native_input::{InputCommand, NativeInputSender},
    Config,
};
use zeroize::Zeroizing;

// Standard USB HID Usage Page 7 codes.
const KEY_A: u16 = 0x04;
const KEY_ENTER: u16 = 0x28;
const KEY_BACKSPACE: u16 = 0x2A;
const KEY_SPACE: u16 = 0x2C;
const KEY_LCTRL: u16 = 0xE0;

pub(crate) enum Feedback {
    Progress(String),
    Success(String),
    Error(String),
}

enum Outcome {
    Typed { auto: bool },
    NotSaved,
    Aborted,
    Error(String),
}

#[derive(Default)]
pub(crate) struct State {
    auto_attempted: bool,
    job: Option<mpsc::Receiver<Outcome>>,
}

impl State {
    pub(crate) fn reset(&mut self) {
        self.auto_attempted = false;
        self.job = None;
    }

    pub(crate) fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub(crate) fn poll(
        &mut self,
        ctx: &egui::Context,
        config: Option<&Config>,
        device_id: Option<&str>,
        is_primary_view: bool,
        handle: &ControllerHandle,
        frames_received: u64,
    ) -> Option<Feedback> {
        if let Some(rx) = self.job.as_ref() {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.job = None;
                    return match outcome {
                        Outcome::Typed { auto: true } => Some(Feedback::Success(
                            uu_i18n::text("已自动输入 Windows 登录密码").into(),
                        )),
                        Outcome::Typed { auto: false } => Some(Feedback::Success(
                            uu_i18n::text("已输入 Windows 登录密码").into(),
                        )),
                        Outcome::NotSaved => Some(Feedback::Error(
                            uu_i18n::text("系统凭据库中未找到此设备的 Windows 登录密码").into(),
                        )),
                        Outcome::Aborted => None,
                        Outcome::Error(error) => Some(Feedback::Error(error)),
                    };
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.job = None;
                    return Some(Feedback::Error(
                        uu_i18n::text("自动输入 Windows 登录密码任务异常中断").into(),
                    ));
                }
            }
        }

        if self.auto_attempted || !is_primary_view || frames_received == 0 {
            return None;
        }
        let (Some(config), Some(device_id), Some(input)) =
            (config, device_id, handle.native_input.as_ref())
        else {
            return None;
        };
        let stats = &handle.stats;
        if !stats.capabilities.allows(Capability::Input)
            || !stats.native_text_supported.load(Ordering::Acquire)
        {
            return None;
        }
        let locked = stats
            .desktop_lock
            .status()
            .is_some_and(|status| status.originally_locked == Some(true));
        if !locked {
            return None;
        }
        // Only check the tiny non-secret marker file; never touch the OS vault
        // for devices that haven't saved a Windows login password.
        let Some(prefs) = device_login_secret::prefs(config, device_id) else {
            self.auto_attempted = true;
            return None;
        };
        self.auto_attempted = true;
        if !prefs.auto_unlock {
            return None;
        }
        self.spawn(ctx, config.clone(), device_id.to_owned(), input.clone(), stats.clone(), true);
        Some(Feedback::Progress(
            uu_i18n::text("检测到远端锁屏，正在自动输入 Windows 登录密码…").into(),
        ))
    }

    pub(crate) fn trigger_manual(
        &mut self,
        ctx: &egui::Context,
        config: Option<&Config>,
        device_id: Option<&str>,
        handle: &ControllerHandle,
    ) -> Result<String, String> {
        if self.job.is_some() {
            return Err(uu_i18n::text("正在输入 Windows 登录密码，请稍候…").into());
        }
        let Some(config) = config else {
            return Err(uu_i18n::text("当前配置不可用，无法读取已保存密码").into());
        };
        let Some(device_id) = device_id else {
            return Err(uu_i18n::text("仅已保存的设备支持记住 Windows 登录密码").into());
        };
        let Some(input) = handle.native_input.as_ref() else {
            return Err(uu_i18n::text("当前连接不支持键盘自动输入").into());
        };
        if !handle.stats.capabilities.allows(Capability::Input) {
            return Err(uu_i18n::text("当前会话没有远端键盘控制权限").into());
        }
        if !handle.stats.native_text_supported.load(Ordering::Acquire) {
            return Err(uu_i18n::text("当前被控端不支持文本密码输入（需 Windows 被控端）").into());
        }
        if device_login_secret::prefs(config, device_id).is_none() {
            return Err(uu_i18n::text("尚未为此设备保存 Windows 登录密码，请在设备详情页设置").into());
        }
        self.auto_attempted = true;
        self.spawn(
            ctx,
            config.clone(),
            device_id.to_owned(),
            input.clone(),
            handle.stats.clone(),
            false,
        );
        Ok(uu_i18n::text("正在输入 Windows 登录密码…").into())
    }

    fn spawn(
        &mut self,
        ctx: &egui::Context,
        config: Config,
        device_id: String,
        input: NativeInputSender,
        stats: Arc<MediaStats>,
        auto: bool,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let outcome = match device_login_secret::load(&config, &device_id) {
                Ok(Some((password, prefs))) => {
                    let initial_delay = if auto {
                        Duration::from_millis(300)
                    } else {
                        Duration::from_millis(50)
                    };
                    if type_unlock_sequence(&input, &stats, password, prefs, initial_delay, true) {
                        Outcome::Typed { auto }
                    } else {
                        Outcome::Aborted
                    }
                }
                Ok(None) => Outcome::NotSaved,
                Err(error) => Outcome::Error(uu_i18n::format!(
                    "无法从系统凭据库读取 Windows 登录密码：{error:#}"
                )),
            };
            let _ = tx.send(outcome);
            ctx.request_repaint();
        });
        self.job = Some(rx);
    }
}

fn can_send(input: &NativeInputSender, stats: &MediaStats) -> bool {
    input.requested()
        && !stats.native_media_retired.load(Ordering::Acquire)
        && stats.capabilities.allows(Capability::Input)
}

fn send_key(input: &NativeInputSender, usage: u16, pressed: bool) -> bool {
    input.send(InputCommand::Key { usage, pressed }).is_ok()
}

fn maybe_sleep(duration: Duration, sleep: bool) {
    if sleep && !duration.is_zero() {
        std::thread::sleep(duration);
    }
}

/// Executes the lock-screen dismissal + clear + Unicode password entry sequence.
/// Returns `true` if the full sequence was queued, or `false` if aborted because
/// the session ended or input control was revoked.
fn type_unlock_sequence(
    input: &NativeInputSender,
    stats: &MediaStats,
    password: Zeroizing<String>,
    prefs: UnlockPrefs,
    initial_delay: Duration,
    sleep: bool,
) -> bool {
    maybe_sleep(initial_delay, sleep);
    if !can_send(input, stats) {
        return false;
    }

    // 1. Release any held local/remote modifiers so Space & Ctrl+A behave cleanly.
    input.release_all();
    maybe_sleep(Duration::from_millis(80), sleep);
    if !can_send(input, stats) {
        return false;
    }

    // 2. Tap Space to dismiss the Windows 10/11 Lock Screen curtain if closed.
    //    If the password box was already focused, this types a single space
    //    which step 3 clears immediately.
    if !send_key(input, KEY_SPACE, true) {
        return false;
    }
    maybe_sleep(Duration::from_millis(35), sleep);
    if !send_key(input, KEY_SPACE, false) {
        return false;
    }

    // Wait for LogonUI curtain animation to slide up and focus the password box.
    maybe_sleep(Duration::from_millis(800), sleep);
    if !can_send(input, stats) {
        return false;
    }

    // 3. Ctrl+A then Backspace to clear any accidental space or stale characters.
    if !send_key(input, KEY_LCTRL, true) {
        return false;
    }
    maybe_sleep(Duration::from_millis(25), sleep);
    if !send_key(input, KEY_A, true) {
        return false;
    }
    maybe_sleep(Duration::from_millis(35), sleep);
    if !send_key(input, KEY_A, false) {
        return false;
    }
    maybe_sleep(Duration::from_millis(25), sleep);
    if !send_key(input, KEY_LCTRL, false) {
        return false;
    }
    maybe_sleep(Duration::from_millis(45), sleep);
    if !send_key(input, KEY_BACKSPACE, true) {
        return false;
    }
    maybe_sleep(Duration::from_millis(35), sleep);
    if !send_key(input, KEY_BACKSPACE, false) {
        return false;
    }
    maybe_sleep(Duration::from_millis(90), sleep);
    if !can_send(input, stats) {
        return false;
    }

    // 4. Send the Unicode password (Zeroizing clears it on drop).
    if input.send_text(password).is_err() {
        return false;
    }

    // 5. Optionally press Enter to submit.
    if prefs.press_enter {
        maybe_sleep(Duration::from_millis(150), sleep);
        if !can_send(input, stats) {
            return false;
        }
        if !send_key(input, KEY_ENTER, true) {
            return false;
        }
        maybe_sleep(Duration::from_millis(35), sleep);
        if !send_key(input, KEY_ENTER, false) {
            return false;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlock_key_usages_are_valid_hid_mappings() {
        for usage in [KEY_A, KEY_ENTER, KEY_BACKSPACE, KEY_SPACE, KEY_LCTRL] {
            assert!(
                uu_input::KeyCode(usage).mapping().is_ok(),
                "HID usage 0x{usage:02x} must map cleanly"
            );
        }
    }

    #[tokio::test]
    async fn unlock_sequence_respects_press_enter_preference_and_input_grant() {
        let (sender, mut receiver) = uu_core::native_input::channel(true);
        let stats = MediaStats::default();
        stats.capabilities.enable(Capability::Input, true);

        // With press_enter = true
        assert!(type_unlock_sequence(
            &sender,
            &stats,
            Zeroizing::new("Test!123".into()),
            UnlockPrefs {
                auto_unlock: true,
                press_enter: true,
            },
            Duration::ZERO,
            false,
        ));

        // Drain via next_protocol (which skips the native text packet, so we verify
        // Reset + Space + Ctrl+A + Backspace + Enter).
        let mut cmds = Vec::new();
        while let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(20), receiver.next_protocol()).await
        {
            cmds.push(cmd);
        }
        assert!(matches!(cmds[0], uu_core::native_input::ProtocolCommand::Reset));
        assert!(matches!(
            cmds.last(),
            Some(uu_core::native_input::ProtocolCommand::Input(
                InputCommand::Key {
                    usage: KEY_ENTER,
                    pressed: false
                }
            ))
        ));

        // With press_enter = false (e.g. Windows Hello PIN)
        assert!(type_unlock_sequence(
            &sender,
            &stats,
            Zeroizing::new("123456".into()),
            UnlockPrefs {
                auto_unlock: true,
                press_enter: false,
            },
            Duration::ZERO,
            false,
        ));
        let mut pin_cmds = Vec::new();
        while let Ok(Some(cmd)) =
            tokio::time::timeout(Duration::from_millis(20), receiver.next_protocol()).await
        {
            pin_cmds.push(cmd);
        }
        assert!(matches!(
            pin_cmds.last(),
            Some(uu_core::native_input::ProtocolCommand::Input(
                InputCommand::Key {
                    usage: KEY_BACKSPACE,
                    pressed: false
                }
            ))
        ));

        // Without input capability, aborts cleanly.
        stats.capabilities.enable(Capability::Input, false);
        assert!(!type_unlock_sequence(
            &sender,
            &stats,
            Zeroizing::new("Test!123".into()),
            UnlockPrefs::default(),
            Duration::ZERO,
            false,
        ));
    }
}

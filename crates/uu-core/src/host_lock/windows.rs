use super::{Backend, Desktop};
use anyhow::{ensure, Context, Result};
use std::{
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::{
    RemoteDesktop::*, Shutdown::LockWorkStation, Threading::GetCurrentProcessId,
};

pub(super) struct System;
impl Backend for System {
    fn desktop(&self) -> Result<Desktop> {
        let mut session = 0;
        ensure!(
            unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } != 0,
            "无法查询主机桌面会话"
        );
        ensure!(
            session != 0 && session == unsafe { WTSGetActiveConsoleSessionId() },
            "主机当前不在物理控制台桌面"
        );
        let mut buffer = ptr::null_mut();
        let mut bytes = 0;
        ensure!(
            unsafe {
                WTSQuerySessionInformationW(
                    WTS_CURRENT_SERVER_HANDLE,
                    session,
                    WTSSessionInfoEx,
                    &mut buffer,
                    &mut bytes,
                )
            } != 0,
            "无法查询 Windows 锁屏状态：{}",
            std::io::Error::last_os_error()
        );
        struct Buffer(*mut u16);
        impl Drop for Buffer {
            fn drop(&mut self) {
                unsafe {
                    WTSFreeMemory(self.0.cast());
                }
            }
        }
        let buffer = Buffer(buffer);
        ensure!(
            !buffer.0.is_null() && bytes as usize >= std::mem::size_of::<WTSINFOEXW>(),
            "Windows 锁屏状态不完整"
        );
        let info = unsafe { &*buffer.0.cast::<WTSINFOEXW>() };
        ensure!(info.Level == 1, "Windows 锁屏状态版本不支持");
        let info = unsafe { info.Data.WTSInfoExLevel1 };
        ensure!(
            info.SessionId == session && matches!(info.SessionFlags, 0 | 1),
            "Windows 锁屏状态尚未就绪"
        );
        Ok(Desktop {
            session,
            logon: info.LogonTime,
            locked: info.SessionFlags == WTS_SESSIONSTATE_LOCK as i32,
        })
    }
    fn lock(&self, expected: Desktop) -> Result<()> {
        let current = self.desktop()?;
        ensure!(
            current.session == expected.session
                && (expected.logon == 0 || current.logon == expected.logon),
            "主机登录会话已改变，未对其他用户执行锁屏"
        );
        if current.locked {
            return Ok(());
        }
        // This dedicated windowless worker follows the interactive input
        // desktop. Never invoke a shell or synthesize Win+L/Ctrl+Alt+Delete.
        uu_input::windows_desktop::sync_input_desktop().context("无法绑定待锁定的桌面")?;
        ensure!(
            unsafe { LockWorkStation() } != 0,
            "Windows 拒绝锁屏请求：{}",
            std::io::Error::last_os_error()
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let now = self.desktop()?;
            ensure!(
                now.session == current.session && now.logon == current.logon,
                "锁屏期间主机登录会话已改变"
            );
            if now.locked {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "Windows 尚未确认锁屏，请检查主机状态"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

pub(super) fn sas_supported() -> bool {
    true
}

fn enable_shutdown_privilege() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, LUID},
        Security::{
            AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
            TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    let mut token: HANDLE = ptr::null_mut();
    ensure!(
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        } != 0,
        "无法打开进程权限令牌：{}",
        std::io::Error::last_os_error()
    );
    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let token = TokenGuard(token);
    let name: Vec<u16> = "SeShutdownPrivilege".encode_utf16().chain(Some(0)).collect();
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    ensure!(
        unsafe { LookupPrivilegeValueW(ptr::null(), name.as_ptr(), &mut luid) } != 0,
        "无法查询关机权限标识：{}",
        std::io::Error::last_os_error()
    );
    let mut privileges: TOKEN_PRIVILEGES = unsafe { std::mem::zeroed() };
    privileges.PrivilegeCount = 1;
    privileges.Privileges[0].Luid = luid;
    privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    ensure!(
        unsafe {
            AdjustTokenPrivileges(
                token.0,
                0,
                &privileges,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } != 0,
        "无法启用关机权限：{}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

pub(super) fn execute_system_action(action: super::SystemAction) -> Result<()> {
    use super::SystemAction;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::{
        LibraryLoader::{GetProcAddress, LoadLibraryW},
        Shutdown::{
            InitiateSystemShutdownExW, SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_OTHER,
            SHTDN_REASON_MINOR_MAINTENANCE,
        },
    };
    match action {
        SystemAction::SendSas => {
            let dll: Vec<u16> = "sas.dll".encode_utf16().chain(Some(0)).collect();
            let module = unsafe { LoadLibraryW(dll.as_ptr()) };
            ensure!(!module.is_null(), "无法加载 Windows 安全注意组件 sas.dll");
            let symbol = unsafe { GetProcAddress(module, b"SendSAS\0".as_ptr()) };
            if let Some(func) = symbol {
                let send_sas: unsafe extern "system" fn(i32) =
                    unsafe { std::mem::transmute(func) };
                unsafe { send_sas(0) };
                unsafe { FreeLibrary(module) };
                Ok(())
            } else {
                unsafe { FreeLibrary(module) };
                anyhow::bail!("当前系统未提供 SendSAS 接口，请启用 Windows 后台服务后重试")
            }
        }
        SystemAction::Reboot | SystemAction::Shutdown => {
            enable_shutdown_privilege()?;
            let reboot = if matches!(action, SystemAction::Reboot) {
                1
            } else {
                0
            };
            let reason = SHTDN_REASON_MAJOR_OTHER
                | SHTDN_REASON_MINOR_MAINTENANCE
                | SHTDN_REASON_FLAG_PLANNED;
            ensure!(
                unsafe {
                    InitiateSystemShutdownExW(
                        ptr::null(),
                        ptr::null(),
                        2,
                        0,
                        reboot,
                        reason,
                    )
                } != 0,
                "Windows 拒绝电源操作请求：{}",
                std::io::Error::last_os_error()
            );
            Ok(())
        }
        SystemAction::Sleep => {
            enable_shutdown_privilege()?;
            let dll: Vec<u16> = "powrprof.dll".encode_utf16().chain(Some(0)).collect();
            let module = unsafe { LoadLibraryW(dll.as_ptr()) };
            ensure!(!module.is_null(), "无法加载 Windows 电源管理组件 powrprof.dll");
            let symbol = unsafe { GetProcAddress(module, b"SetSuspendState\0".as_ptr()) };
            let Some(func) = symbol else {
                unsafe { FreeLibrary(module) };
                anyhow::bail!("当前系统不支持 SetSuspendState 休眠接口");
            };
            let set_suspend: unsafe extern "system" fn(u8, u8, u8) -> u8 =
                unsafe { std::mem::transmute(func) };
            let module_addr = module as usize;
            std::thread::Builder::new()
                .name("host-windows-sleep".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    unsafe {
                        let _ = set_suspend(0, 0, 0);
                        FreeLibrary(module_addr as _);
                    }
                })?;
            Ok(())
        }
    }
}

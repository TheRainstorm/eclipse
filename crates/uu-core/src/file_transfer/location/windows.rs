//! The media process has no process-launch privileges. Hand a single-use
//! reference to SCM, which resolves it over the private media pipe. Neither
//! the network nor the owner pipe can supply a pathname or a program.
use super::Saved;
use crate::service_admin::{windows::*, Request, Response};
use anyhow::{ensure, Context, Result};
use std::{
    collections::HashMap,
    ffi::OsString,
    os::windows::{ffi::OsStringExt, io::AsRawHandle},
    path::{Path, PathBuf},
    ptr,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use uuid::Uuid;
use windows_sys::Win32::{
    Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION},
    System::{
        Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED},
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken},
        SystemInformation::GetWindowsDirectoryW,
        Threading::*,
    },
    UI::Shell::{ILCreateFromPathW, SHOpenFolderAndSelectItems},
};

pub(super) fn identity(file: &std::fs::File) -> Result<(u64, u64)> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    winok(unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) })?;
    Ok((
        info.dwVolumeSerialNumber.into(),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

fn pending() -> &'static Mutex<HashMap<Uuid, Saved>> {
    static REQUESTS: OnceLock<Mutex<HashMap<Uuid, Saved>>> = OnceLock::new();
    REQUESTS.get_or_init(Default::default)
}

pub fn take_received_file(id: Uuid) -> Result<(PathBuf, u32)> {
    let saved = pending()
        .lock()
        .unwrap()
        .remove(&id)
        .context("文件位置请求已失效")?;
    let mut session = 0;
    winok(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) })?;
    saved.verify()?;
    Ok((saved.path, session))
}

pub(super) fn reveal(file: &Saved, path: &Path) -> Result<()> {
    if process_user(unsafe { GetCurrentProcess() })? == "S-1-5-18" {
        let profile = Paths::discover()?
            .active_profile()?
            .context("当前后台未绑定用户配置")?;
        let id = Uuid::new_v4();
        let request = Request::Scoped {
            profile: profile.info.id,
            request: Box::new(Request::RevealReceived { id }),
        };
        {
            let mut jobs = pending().lock().unwrap();
            ensure!(jobs.len() < 4, "打开位置请求过多");
            jobs.insert(id, file.clone());
        }
        let outcome = tokio::runtime::Handle::current().block_on(async {
            tokio::time::timeout(Duration::from_secs(7), request_owner(request)).await
        });
        pending().lock().unwrap().remove(&id);
        return match outcome {
            Ok(Ok(Response::Applied)) => Ok(()),
            Ok(Ok(Response::Error { message })) => anyhow::bail!("{message}"),
            _ => anyhow::bail!("无法确认远端文件管理器是否已打开"),
        };
    }
    // Called on a dedicated worker. A full item ID selects the exact file
    // even when its name contains a comma or a space.
    unsafe {
        ensure!(
            CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0,
            "无法初始化文件管理器"
        );
        let item = ILCreateFromPathW(wide(path).as_ptr());
        let result = if item.is_null() {
            -1
        } else {
            let result = SHOpenFolderAndSelectItems(item, 0, ptr::null(), 0);
            CoTaskMemFree(item.cast());
            result
        };
        CoUninitialize();
        ensure!(result >= 0, "无法打开接收文件所在位置");
    }
    Ok(())
}

pub fn reveal_for_owner(path: &Path, session: u32) -> Result<()> {
    let owner = Paths::discover()?.manifest()?.owner_sid;
    ensure!(
        session != 0 && session != u32::MAX && session == unsafe { WTSGetActiveConsoleSessionId() },
        "接收端桌面已切换"
    );
    let mut raw = ptr::null_mut();
    winok(unsafe { WTSQueryUserToken(session, &mut raw) }).context("请先登录接收端桌面")?;
    let token = Handle(raw);
    ensure!(token_user(token.0)? == owner, "接收端桌面用户已切换");
    let mut buf = [0u16; 260];
    let len = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    ensure!(len > 0 && len < buf.len(), "找不到系统文件管理器");
    let root = PathBuf::from(OsString::from_wide(&buf[..len]));
    let explorer = root.join("explorer.exe");
    let name = path.to_str().context("文件名无法由资源管理器表示")?;
    ensure!(
        path.is_absolute()
            && path.is_file()
            && !name.contains(['"', '\0'])
            && name.encode_utf16().count() < 260,
        "文件位置无效或路径过长"
    );
    let mut command = wide(format!(r#""{}" /select,"{}""#, explorer.display(), name));
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of_val(&startup) as u32;
    let mut desktop = wide(r"winsta0\default");
    startup.lpDesktop = desktop.as_mut_ptr();
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    ensure!(
        session == unsafe { WTSGetActiveConsoleSessionId() },
        "接收端桌面已切换"
    );
    let mut env = ptr::null_mut();
    winok(unsafe { CreateEnvironmentBlock(&mut env, token.0, 0) })?;
    let launched = winok(unsafe {
        CreateProcessAsUserW(
            token.0,
            wide(&explorer).as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            env,
            wide(&root).as_ptr(),
            &startup,
            &mut process,
        )
    });
    unsafe {
        DestroyEnvironmentBlock(env);
    }
    launched.context("无法在接收端用户桌面打开资源管理器")?;
    drop(Handle(process.hThread));
    drop(Handle(process.hProcess));
    Ok(())
}

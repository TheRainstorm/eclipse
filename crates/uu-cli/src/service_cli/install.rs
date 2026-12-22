use super::*;
use anyhow::{ensure, Context};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, os::windows::fs::MetadataExt, path::Path};
use uu_core::service_admin::deployment::{ManifestState, Package, ServiceOrder};
use windows_sys::Win32::Security::Authorization::*;
struct InstallationLock(Handle);
#[derive(Debug)]
pub(super) struct InstallationPending;
impl std::fmt::Display for InstallationPending {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str("another service installation is still in progress") }
}
impl std::error::Error for InstallationPending {}
#[derive(Debug)]
pub(super) struct Superseded;
impl std::fmt::Display for Superseded {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str("automatic replacement was superseded by the installed service") }
}
impl std::error::Error for Superseded {}
pub(super) fn deferred_exit_code(error:&anyhow::Error, automatic:bool)->Option<i32> {
    use uu_core::service_admin::deployment::*;
    if error.is::<InstallationPending>() { Some(DEFERRED_INSTALLATION) }
    else if automatic && error.is::<Superseded>() { Some(SUPERSEDED) }
    else if automatic && error.is::<DeferredBusy>() { Some(DEFERRED_HOST) }
    else { None }
}
impl Drop for InstallationLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0 .0);
        }
    }
}
fn installation_lock() -> Result<InstallationLock> {
    let descriptor = Descriptor::administrators()?;
    let attributes = descriptor.attributes();
    let handle = Handle(unsafe {
        CreateMutexW(
            &attributes,
            0,
            wide("Global\\EclipseRemoteHost.install").as_ptr(),
        )
    });
    ensure!(!handle.0.is_null(), "无法锁定服务安装状态");
    // A real owner may be staging or stopping its host. Wait for that same
    // transaction rather than treating an ordinary concurrent update as error.
    let result = unsafe { WaitForSingleObject(handle.0, 30_000) };
    if result == WAIT_TIMEOUT { return Err(InstallationPending.into()); }
    ensure!(
        result == WAIT_OBJECT_0 || result == WAIT_ABANDONED,
        "无法取得服务安装所有权：{}", std::io::Error::last_os_error()
    );
    Ok(InstallationLock(handle))
}
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    Storage::FileSystem::*,
    System::{RemoteDesktop::*, Threading::*},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AclKind {
    Protected,
    ServiceDirectory,
    ServiceManifest,
}
impl AclKind {
    fn allows_authenticated(self, mask: u32) -> bool {
        match self {
            Self::Protected => false,
            // FX grants traverse and read attributes on directories, without
            // FILE_LIST_DIRECTORY (listing) or any right to service binaries.
            Self::ServiceDirectory => mask & !FILE_GENERIC_EXECUTE == 0,
            // The owner GUI only needs to read the manifest by exact path.
            Self::ServiceManifest => mask & !FILE_GENERIC_READ == 0,
        }
    }
    fn descriptor(self) -> Result<Descriptor> {
        match self {
            Self::Protected => Descriptor::administrators(),
            Self::ServiceDirectory => Descriptor::service_directory(),
            Self::ServiceManifest => Descriptor::service_manifest(),
        }
    }
    fn invalid_rule(self) -> &'static str {
        match self {
            Self::Protected => "后台服务路径包含无法验证的权限规则",
            Self::ServiceDirectory => "后台服务目录包含无法验证的权限规则",
            Self::ServiceManifest => "后台服务版本清单包含无法验证的权限规则",
        }
    }
    fn invalid_public(self) -> &'static str {
        match self {
            Self::Protected => "后台服务路径仍允许普通用户访问，请移走该目录后重新安装",
            Self::ServiceDirectory => "后台服务目录允许普通用户执行或列出内容",
            Self::ServiceManifest => "后台服务版本清单权限无效",
        }
    }
    fn verify_context(self) -> &'static str {
        match self {
            Self::Protected => "核验服务路径权限失败",
            Self::ServiceDirectory => "核验服务目录权限失败",
            Self::ServiceManifest => "核验服务版本清单权限失败",
        }
    }
}

fn verify_acl(path: &[u16], kind: AclKind) -> Result<()> {
    let mut owner = ptr::null_mut();
    let mut dacl = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let error = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    ensure!(
        error == ERROR_SUCCESS,
        "无法核验后台服务目录权限（{error}）"
    );
    let _descriptor = Descriptor(descriptor);
    let trusted = |sid: &str| sid == "S-1-5-18" || sid == "S-1-5-32-544";
    ensure!(
        trusted(&sid_string(owner)?),
        "后台服务路径由普通用户拥有，请移走该目录后重新安装"
    );
    ensure!(!dacl.is_null(), "后台服务路径缺少访问控制");
    let mut information: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    winok(unsafe {
        GetAclInformation(
            dacl,
            (&mut information as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of_val(&information) as u32,
            AclSizeInformation,
        )
    })?;
    for index in 0..information.AceCount {
        let mut ace = ptr::null_mut();
        winok(unsafe { GetAce(dacl, index, &mut ace) })?;
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        ensure!(
            header.AceType
                == windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE as u8,
            kind.invalid_rule()
        );
        let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = ptr::addr_of!(allowed.SidStart).cast_mut().cast();
        let sid = sid_string(sid)?;
        if trusted(&sid) {
            continue;
        }
        // Earlier builds created private subdirectories under the service state
        // tree with OWNER RIGHTS (S-1-3-4). Because owner was already verified
        // to be SYSTEM or Administrators above, S-1-3-4 grants access only to
        // that trusted owner before protect_with normalizes the DACL below.
        if kind == AclKind::Protected && sid == "S-1-3-4" {
            continue;
        }
        // Only an exact-path read for the version manifest and traverse
        // access for its parent directories are public. Never grant write,
        // delete, list or execute access on service binaries.
        ensure!(
            sid == "S-1-5-11" && kind.allows_authenticated(allowed.Mask),
            kind.invalid_public()
        );
    }
    Ok(())
}

fn protect_with(path: &Path, kind: AclKind) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("检查受保护服务路径失败：{}", path.display()))?;
    ensure!(
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "后台服务目录不能包含重解析点"
    );
    match kind {
        AclKind::ServiceDirectory => ensure!(meta.is_dir(), "后台服务目录无效"),
        AclKind::ServiceManifest => ensure!(meta.is_file(), "后台服务版本清单无效"),
        AclKind::Protected => {}
    }
    // Windows canonicalize produces an extended-length path for Win32 calls
    // that would otherwise use MAX_PATH.
    let extended = path.canonicalize().with_context(|| format!("解析受保护服务路径失败：{}", path.display()))?;
    let name = wide(extended.as_os_str());
    verify_acl(&name, kind).with_context(|| format!("{}：{}", kind.verify_context(), path.display()))?;
    let descriptor = kind.descriptor()?;
    winok(unsafe {
        SetFileSecurityW(
            name.as_ptr(),
            OWNER_SECURITY_INFORMATION
                | GROUP_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor.0,
        )
    }).with_context(|| format!("设置服务路径权限失败：{}", path.display()))?;
    Ok(())
}

pub fn protect(path: &Path) -> Result<()> {
    protect_with(path, AclKind::Protected)
}

fn protect_service_directory(path: &Path) -> Result<()> {
    protect_with(path, AclKind::ServiceDirectory)
}

fn protect_version_manifest(path: &Path) -> Result<()> {
    protect_with(path, AclKind::ServiceManifest)
}

fn create_directory(path: &Path, descriptor: &Descriptor) -> Result<()> {
    if !path.try_exists().with_context(|| format!("检查服务目录失败：{}", path.display()))? {
        let parent = path.parent().context("缺少受保护服务目录的上级路径")?;
        let name = path.file_name().context("缺少受保护服务目录名称")?;
        let extended = parent.canonicalize().with_context(|| format!("解析受保护服务目录失败：{}", parent.display()))?.join(name);
        let attributes = descriptor.attributes();
        winok(unsafe { CreateDirectoryW(wide(extended.as_os_str()).as_ptr(), &attributes) })
            .with_context(|| format!("创建受保护服务目录失败：{}", path.display()))?;
    }
    Ok(())
}

pub fn directory(path: &Path) -> Result<()> {
    let descriptor = Descriptor::administrators()?;
    create_directory(path, &descriptor)?;
    protect(path)
}

fn service_directory(path: &Path) -> Result<()> {
    let descriptor = Descriptor::service_directory()?;
    create_directory(path, &descriptor)?;
    protect_service_directory(path)
}

fn protect_tree(path: &Path) -> Result<()> {
    protect(path)?;
    if path.is_dir() {
        let list = || format!("枚举受保护服务目录失败：{}", path.display());
        for item in fs::read_dir(path).with_context(list)? {
            protect_tree(&item.with_context(list)?.path())?;
        }
    }
    Ok(())
}

fn protect_service_tree(path: &Path) -> Result<()> {
    protect_service_directory(path)?;
    let list = || format!("枚举受保护服务目录失败：{}", path.display());
    for item in fs::read_dir(path).with_context(list)? {
        let item = item.with_context(list)?;
        // Only the root build manifest is public. A plugin may also have
        // a version.json, and its directory must stay private.
        if item.file_name() == "version.json" && item.file_type()?.is_file() {
            protect_version_manifest(&item.path())?;
        } else {
            protect_tree(&item.path())?;
        }
    }
    Ok(())
}
fn regular(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let read = || format!("读取服务部署文件失败：{}", path.display());
    let meta = fs::symlink_metadata(path).with_context(read)?;
    ensure!(
        meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && meta.len() <= limit,
        "迁移源必须是有界普通文件"
    );
    let mut bytes = Vec::new();
    fs::File::open(path).with_context(read)?
        .take(limit + 1)
        .read_to_end(&mut bytes).with_context(read)?;
    ensure!(bytes.len() as u64 <= limit, "迁移源文件过大");
    Ok(bytes)
}
fn copy(source: &Path, destination: &Path) -> Result<()> {
    let bytes = regular(source, 1024 * 1024)?;
    fs::write(destination, bytes).with_context(|| format!("写入服务部署文件失败：{}", destination.display()))?;
    protect(destination)
}
pub fn install(source: PathBuf) -> Result<()> {
    install_profile(source, false)
}
pub fn install_profile(source: PathBuf, independent: bool) -> Result<()> {
    install_with_policy(source, independent, false)
}
pub fn install_with_policy(source: PathBuf, independent: bool, defer_if_busy: bool) -> Result<()> {
    administrator_file_owner()?;
    let _lock = installation_lock()?;
    let package = std::env::current_exe()?
        .parent()
        .context("无法确定安装包目录")?
        .to_path_buf();
    install_from_profile_locked(source.clone(), package, true, independent, defer_if_busy)?;
    // The package installer is one product update. Reuse the exact, bounded
    // import transaction for extensions the console owner already enabled.
    // An import failure leaves the updated core running and reports the
    // remaining step instead of claiming that every component was updated.
    if source.join(uu_core::plugins::Preferences::FILE).try_exists()? {
        import_plugins_locked(source, defer_if_busy).context("Eclipse 已更新，插件同步尚未完成")?;
    }
    Ok(())
}
fn interactive_owner(session: u32) -> Result<String> {
    ensure!(session != 0 && session != u32::MAX, "请从已登录的 Windows 用户桌面安装或管理后台服务");
    fn field(session: u32, kind: WTS_INFO_CLASS) -> Result<Vec<u16>> {
        let mut value = ptr::null_mut();
        let mut bytes = 0;
        winok(unsafe {
            WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                session,
                kind,
                &mut value,
                &mut bytes,
            )
        })
        .context("读取登录用户身份失败")?;
        struct Buffer(*mut u16);
        impl Drop for Buffer {
            fn drop(&mut self) {
                unsafe {
                    WTSFreeMemory(self.0.cast());
                }
            }
        }
        let value = Buffer(value);
        ensure!(
            !value.0.is_null() && bytes >= 2 && bytes <= 65536 && bytes % 2 == 0,
            "登录用户身份无效"
        );
        let data = unsafe { std::slice::from_raw_parts(value.0, bytes as usize / 2) };
        ensure!(data.last() == Some(&0), "登录用户身份缺少结尾");
        Ok(data[..data.len() - 1].to_vec())
    }
    let user = field(session, WTSUserName)?;
    ensure!(!user.is_empty(), "请先登录需要共享的 Windows 用户");
    let mut name = field(session, WTSDomainName)?;
    if !name.is_empty() {
        name.push(b'\\' as u16);
    }
    name.extend(user);
    name.push(0);
    let (mut size, mut domain_length, mut kind) = (0, 0, 0);
    unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
            &mut domain_length,
            &mut kind,
        );
    }
    ensure!(
        size > 0 && size < 65536 && domain_length < 32768,
        "无法解析登录用户 SID"
    );
    let mut sid = vec![
        0usize;
        (size as usize + std::mem::size_of::<usize>() - 1)
            / std::mem::size_of::<usize>()
    ];
    let mut domain = vec![0u16; domain_length as usize];
    winok(unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut size,
            domain.as_mut_ptr(),
            &mut domain_length,
            &mut kind,
        )
    })
    .context("解析登录用户 SID 失败")?;
    ensure!(kind == SidTypeUser, "登录身份不是 Windows 用户");
    sid_string(sid.as_mut_ptr().cast())
}
fn install_from(source: PathBuf, package: PathBuf, require_interactive: bool) -> Result<()> {
    install_from_profile(source, package, require_interactive, false, false)
}
/// Import user-writable configuration with that user's token. In particular a
/// junction raced into the source must never turn installation into a reader
/// of protected System/administrator files that are later exported to a user.
fn as_source_user<T>(owner:&str, operation:impl FnOnce()->Result<T>) -> Result<T> {
    let token = if process_user(unsafe{GetCurrentProcess()})?==owner {
        let mut original=ptr::null_mut();
        winok(unsafe{OpenProcessToken(GetCurrentProcess(),TOKEN_QUERY|TOKEN_DUPLICATE,&mut original)})?;
        let original=Handle(original);let mut limited=ptr::null_mut();
        // A linked token can be identification-only. A restricted primary
        // token retains this user's filesystem identity, disables privileged
        // groups, and can be impersonated for the bounded source operation.
        winok(unsafe{CreateRestrictedToken(original.0,LUA_TOKEN|DISABLE_MAX_PRIVILEGE,0,ptr::null(),0,ptr::null(),0,ptr::null(),&mut limited)})?;
        Handle(limited)
    } else {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow,GetWindowThreadProcessId};
        let shell=unsafe{GetShellWindow()};ensure!(!shell.is_null(),"无法取得配置所属用户的桌面令牌；请从该用户的 Eclipse 窗口启用服务。");
        let mut pid=0;unsafe{GetWindowThreadProcessId(shell,&mut pid);}
        let process=Handle(unsafe{OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,0,pid)});
        ensure!(!process.0.is_null()&&process_user(process.0)?==owner,"配置所属用户与当前桌面不一致，原配置已保留。");
        let mut token=ptr::null_mut();winok(unsafe{OpenProcessToken(process.0,TOKEN_QUERY|TOKEN_DUPLICATE,&mut token)})?;Handle(token)
    };
    winok(unsafe{ImpersonateLoggedOnUser(token.0)}).context("无法以配置所属用户读取便携资料")?;
    struct User;
    impl Drop for User {fn drop(&mut self){if unsafe{RevertToSelf()}==0 {panic!("cannot restore installer identity after reading user configuration");}}}
    let _user=User;operation()
}
#[derive(Debug)]
pub(super) struct DeferredBusy;
impl std::fmt::Display for DeferredBusy {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.write_str("当前仍有串流连接，请断开后再切换服务配置。")
    }
}
impl std::error::Error for DeferredBusy {}
async fn require_idle() -> Result<()> {
    match request_owner(uu_core::service_admin::Request::Status).await? {
        uu_core::service_admin::Response::Status { snapshot, .. } if snapshot.connections.is_empty() => Ok(()),
        uu_core::service_admin::Response::Status { .. } => Err(DeferredBusy.into()),
        _ => anyhow::bail!("服务尚未确认空闲，已保留原服务。"),
    }
}
fn needs_idle(previous:Option<&str>, selected:Option<&str>, defer_if_busy:bool)->bool {
    defer_if_busy || previous != selected
}
struct IdleReservation { profile: Option<String>, token: String, armed:bool }
impl IdleReservation {
    fn acquire(profile: Option<&uu_core::service_profile::Binding>) -> Result<Self> {
        use uu_core::service_admin::{Request, Response};
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let profile = profile.map(|p|p.info.id.clone());
        let token = uuid::Uuid::new_v4().to_string();
        let request = Request::ConfigurationSwitch { token:token.clone(), release:false };
        runtime.block_on(async {
            require_idle().await?;
            // Historical hosts predate the reservation protocol. Their public
            // status is checked again immediately before the explicit stop.
            if let Some(id) = &profile {
                match request_owner(Request::Scoped { profile:id.clone(), request:Box::new(request) }).await? {
                    Response::Applied => {},
                    Response::Error { message } => { require_idle().await?; anyhow::bail!("{message}"); },
                    _ => anyhow::bail!("服务尚未确认空闲，已保留原服务。"),
                }
            }
            Ok::<_,anyhow::Error>(())
        })?;
        Ok(Self { profile, token, armed:true })
    }
    fn renew(&self)->Result<()> {
        use uu_core::service_admin::{Request,Response};
        let runtime=tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(async {
            require_idle().await?;
            if let Some(profile)=&self.profile {
                let response=request_owner(Request::Scoped{profile:profile.clone(),request:Box::new(Request::ConfigurationSwitch{token:self.token.clone(),release:false})}).await?;
                match response {Response::Applied=>{},Response::Error{message}=>{require_idle().await?;anyhow::bail!("{message}");},_=>anyhow::bail!("服务尚未确认空闲，已保留原服务。")}
            }
            Ok(())
        })
    }
}
impl Drop for IdleReservation {
    fn drop(&mut self) {
        if !self.armed {return;}
        let Some(profile) = &self.profile else { return; };
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
            let _ = runtime.block_on(request_owner(uu_core::service_admin::Request::Scoped {
                profile:profile.clone(), request:Box::new(uu_core::service_admin::Request::ConfigurationSwitch { token:self.token.clone(), release:true })
            }));
        }
    }
}
fn install_from_profile(source: PathBuf, package: PathBuf, require_interactive: bool, independent: bool, defer_if_busy: bool) -> Result<()> {
    let _lock = installation_lock()?;
    install_from_profile_locked(source, package, require_interactive, independent, defer_if_busy)
}

/// Relocate user storage without changing the protected runtime directory. In
/// particular its virtual-display journal/scope and live persistent devices stay
/// in place. All user-path IO uses the original owner's restricted token.
pub(super) fn relocate_profile(request: uu_core::config::ProfileRelocation, application: PathBuf) -> Result<()> {
    require_administrator()?;
    let _installation = installation_lock()?;
    let paths = Paths::discover()?;
    let installed = paths.manifest()?;
    let original = paths.active_profile()?.context("当前后台未绑定可迁移的配置")?;
    ensure!(original.info.id == uu_core::service_profile::directory_key(&request.source.data_dir)?,
        "当前后台属于另一份配置，未移动或停止其服务");
    let mut session = 0;
    winok(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) })?;
    ensure!(interactive_owner(session)? == installed.owner_sid, "后台服务属于另一位 Windows 用户");
    let package = application.parent().context("application directory unavailable")?;
    let desktop = Package::read(package)?;
    ensure!(std::env::current_exe()?.canonicalize()? == package.join("eclipse-cli.exe").canonicalize()?
        && application.canonicalize()? == package.join("eclipse.exe").canonicalize()?,
        "迁移助手必须与当前启动器来自同一完整包");
    uu_core::service_admin::package::verify(package, &desktop.revision)?;
    let host = Package::read(&paths.binary_directory(&installed))?;
    ensure!(host.revision == installed.revision && host.build == installed.build
        && original.matches_build(&host.revision, &host.build), "后台安装记录与当前配置不匹配");
    let _lease = as_source_user(&installed.owner_sid, || {
        request.validate()?;
        request.exclusive_lease()
    })?;
    let before = service_state()?.context("后台服务未注册")?;
    ensure!(matches!(before, SERVICE_RUNNING | SERVICE_STOPPED), "后台服务正在切换状态，请稍后再迁移");
    let moved = original.relocated(request.destination.data_dir.clone())?;
    ensure!(moved.config(&paths.root).data_dir == original.config(&paths.root).data_dir,
        "迁移不能改变后台运行目录");
    let mut idle = if before == SERVICE_RUNNING { Some(IdleReservation::acquire(Some(&original))?) } else { None };
    if let Some(idle) = &idle { idle.renew()?; }
    if before == SERVICE_RUNNING {
        super::stop()?;
        if let Some(idle) = &mut idle { idle.armed = false; }
    }
    let result = (|| -> Result<()> {
        // Stopping normally joins the mirror, but make the final export explicit
        // so a previously unavailable console token cannot leave stale host data.
        let latest = uu_core::service_profile::DataSnapshot::capture(&original.config(&paths.root).data_dir)?;
        as_source_user(&installed.owner_sid, || {
            latest.publish(&original.source())?;
            request.copy()?;
            Ok(())
        })?;
        paths.save_profile(Some(&moved))?;
        protect(&paths.root.join("active-profile.json"))?;
        protect(&paths.root.join("profiles").join(moved.storage_id()).join("profile-binding.json"))?;
        let _ = registration(&paths, &installed)?;
        if before == SERVICE_RUNNING { super::start_registered()?; }
        as_source_user(&installed.owner_sid, || Config::save_config_selection(&application, &request.destination))?;
        Ok(())
    })();
    if let Err(error) = result {
        let rollback = (|| -> Result<()> {
            if service_state()? == Some(SERVICE_RUNNING) { super::stop()?; }
            paths.save_profile(Some(&original))?;
            protect(&paths.root.join("active-profile.json"))?;
            let _ = registration(&paths, &installed)?;
            if before == SERVICE_RUNNING { super::start_registered()?; }
            Ok(())
        })();
        return match rollback {
            Ok(()) => Err(error.context("配置迁移未完成，原服务与原目录已保留")),
            Err(rollback) => Err(error.context(format!("配置迁移未完成，原目录已保留；恢复原服务失败：{rollback:#}"))),
        };
    }
    Ok(())
}
fn require_host_profile_files(root: &Path) -> Result<()> {
    let book=if root.join("device-trust/connections.yaml").try_exists()? {"device-trust/connections.yaml"} else {"device-trust/connections.json"};
    for name in ["device-trust/identity.pk8", book] {
        let path = root.join(name);
        let meta = fs::metadata(&path)
            .with_context(|| format!("检查服务配置必需文件失败：{}", path.display()))?;
        ensure!(meta.is_file(), "服务配置需要普通文件：{}", path.display());
    }
    Ok(())
}
fn install_from_profile_locked(source: PathBuf, package: PathBuf, require_interactive: bool, independent: bool, defer_if_busy: bool) -> Result<()> {
    let mut session = 0;
    winok(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) })?;
    // UAC may use a different administrator's credentials. The service belongs
    // to the caller's logged-in desktop user, including RDP. Installation
    // identity is independent of the physical console the service captures.
    let owner = if require_interactive {
        interactive_owner(session)?
    } else {
        process_user(unsafe { GetCurrentProcess() })?
    };
    ensure!(owner != "S-1-5-18", "安装需要从已登录的 Windows 用户发起");
    let paths = Paths::discover()?;
    if defer_if_busy && !paths.root.join("service.json").try_exists()? {
        return Err(Superseded.into());
    }
    service_directory(&paths.programs)?;
    directory(&paths.root)?;
    let existing = paths.root.join("service.json").try_exists()?;
    if existing {
        protect_tree(&paths.root)?;
        ensure!(
            paths.manifest()?.owner_sid == owner,
            "后台服务属于另一位 Windows 用户，请先移除原安装和配置"
        );
    }
    let previous = if existing {
        Some(paths.manifest()?)
    } else {
        None
    };
    let previous_profile = if existing { paths.active_profile()? } else { None };
    let before = service_state()?;
    ensure!(
        before.is_none() || previous.is_some(),
        "同名 Windows 服务缺少本产品的受保护安装记录，拒绝覆盖"
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&regular(&package.join("version.json"), 64 * 1024)?)?;
    let candidate = Package::from_manifest(&manifest)?;
    let installed = Installed {
        version: 2,
        owner_sid: owner,
        revision: candidate.revision.clone(),
        build: candidate.build.clone(),
    };
    installed.validate()?;
    let profile = if manifest["service_profiles"].as_u64() == Some(1) {
        let mut profile=uu_core::service_profile::Binding::new(source.clone(), installed.revision.clone(), installed.build.clone())?;
        paths.restore_profile_storage(&mut profile)?;
        Some(profile)
    } else { None };
    if defer_if_busy {
        // The GUI may have waited for UAC or another installer. Re-read SCM
        // under the installation lock and bind it to the protected record.
        let Some(previous) = previous.as_ref() else { return Err(Superseded.into()); };
        let selected = profile.as_ref().map(|p| &p.info.id);
        if !matches!(before, Some(SERVICE_RUNNING | SERVICE_STOPPED))
            || previous_profile.as_ref().map(|p| &p.info.id) != selected {
            return Err(Superseded.into());
        }
        let observed = build_status()?;
        let Some(current) = observed.installed.as_ref() else { return Err(Superseded.into()); };
        if Some(observed.state) != before || observed.profile.as_ref() != selected
            || !current.matches(&previous.revision, &previous.build)
            || current.manifest != ManifestState::Verified
            || (observed.state == SERVICE_RUNNING && observed.running.is_none()) {
            return Err(Superseded.into());
        }
        if candidate.automatic_order(Some(current), observed.running.as_ref()) != ServiceOrder::Newer {
            // Repair only the verified manifest and the path leading to it.
            // An older host may have denied ordinary users access even to
            // an otherwise valid legacy manifest. Do not request UAC again.
            let directory = paths.binary_directory(previous);
            protect_service_directory(&paths.programs.join("versions"))?;
            protect_service_directory(&directory)?;
            protect_version_manifest(&directory.join("version.json"))?;
            return Err(Superseded.into());
        }
    }
    let hashes = manifest["sha256"]
        .as_object()
        .context("安装包缺少完整性记录")?;
    let payload=uu_core::service_admin::package::executable_files(&manifest)?;
    // Validate the complete executable set before changing the active service.
    let mut files = Vec::new();
    for name in payload {
        let bytes = regular(&package.join(name), 512 * 1024 * 1024)?;
        ensure!(
            hashes.get(name).and_then(|v| v.as_str())
                == Some(hex::encode(Sha256::digest(&bytes)).as_str()),
            "安装包文件校验失败：{name}"
        );
        files.push((name, bytes));
    }
    let versions = paths.programs.join("versions");
    service_directory(&versions)?;
    let destination = paths.binary_directory(&installed);
    if destination.exists() {
        protect_service_tree(&destination)?;
    } else {
        service_directory(&destination)?;
    }
    for (name, bytes) in files {
        let path = destination.join(name);
        if path.try_exists().with_context(|| format!("检查已部署的服务程序失败：{}", path.display()))? {
            ensure!(
                hex::encode(Sha256::digest(regular(&path, 512 * 1024 * 1024)?)) == hashes[name].as_str().unwrap_or(""),
                "该版本的受保护程序已有不同内容，请保留原文件并重新获取有效安装包：{}", path.display()
            );
            continue;
        }
        fs::write(&path, bytes).with_context(|| format!("写入服务程序文件失败：{}", path.display()))?;
        protect(&path)?;
    }
    let version_file = destination.join("version.json");
    fs::write(&version_file, serde_json::to_vec(&manifest)?)
        .with_context(|| format!("写入服务版本清单失败：{}", version_file.display()))?;
    protect_version_manifest(&version_file)?;
    let reserve = needs_idle(previous_profile.as_ref().map(|p|p.info.id.as_str()), profile.as_ref().map(|p|p.info.id.as_str()), defer_if_busy);
    let mut idle = if before == Some(SERVICE_RUNNING) && reserve { Some(IdleReservation::acquire(previous_profile.as_ref())?) } else { None };
    directory(&paths.root.join("data"))?;
    directory(&paths.root.join("state"))?;
    let config = profile.as_ref().map_or_else(|| paths.config(), |p| p.config(&paths.root));
    if let Some(profile) = &profile {
        let profile_root = paths.root.join("profiles").join(profile.storage_id());
        for dir in [paths.root.join("profiles"), profile_root.clone(), profile_root.join("data"), profile_root.join("state"), config.state_dir.clone()] { directory(&dir)?; }
        if !config.data_dir.try_exists().with_context(|| format!("检查受保护服务配置目录失败：{}", config.data_dir.display()))? {
            let legacy_seed = !independent && existing && previous_profile.is_none();
            let seed = if legacy_seed {
                paths.config().data_dir
            } else { profile.source() };
            let stage = profile_root.join("data").join(format!(".prepare-{}", uuid::Uuid::new_v4()));
            directory(&stage)?;
            let staged = (|| -> Result<()> {
                let capture = || {
                    require_host_profile_files(&seed).context("请先在对应程序目录准备服务配置，再启用此服务")?;
                    uu_core::service_profile::DataSnapshot::capture(&seed)
                };
                let snapshot = if legacy_seed { capture()? } else { as_source_user(&installed.owner_sid, capture)? };
                snapshot.publish(&stage)?;
                protect_tree(&stage)?;
                // Rebase owned absolute credentials to the final directory
                // before publishing the complete profile in one rename.
                let store = uu_core::device_book::Store::open(stage.join("device-trust"))?;
                store.edit(|book| {
                    for service in &mut book.services {
                        for file in std::iter::once(&mut service.token_file).chain(service.certificate.iter_mut()) {
                            if let Ok(suffix) = file.strip_prefix(&stage) { *file = config.data_dir.join(suffix); }
                        }
                    }
                    Ok(())
                })?;
                protect_tree(&stage)?;
                fs::rename(&stage, &config.data_dir)
                    .with_context(|| format!("启用准备好的服务配置目录失败：{}", config.data_dir.display()))?;
                Ok(())
            })();
            if stage.exists() { let _ = fs::remove_dir_all(&stage); }
            staged?;
        }
        require_host_profile_files(&config.data_dir).context("核验服务配置失败，原数据已保留")?;
        uu_core::device_trust::TrustStore::open(config.at("device-trust"))?;
        uu_core::device_book::Store::open(config.at("device-trust"))?.read()?;
    } else {
        directory(&config.data_dir)?;
        directory(&config.state_dir)?;
    }
    if !existing && profile.is_none() {
        let owner_directory = source.join("device-trust");
        let deadline = Instant::now() + Duration::from_secs(8);
        let _source_owner = loop {
            match uu_core::shared_host::HostOwner::claim(&owner_directory) {
                Ok(owner) => break owner,
                Err(error) => {
                    ensure!(
                        Instant::now() < deadline,
                        "请先停止前台共享再安装后台服务：{error}"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };
        let source_store = uu_core::device_book::Store::open(&owner_directory)?;
        let mut book = source_store.read()?;
        book.devices.clear();
        book.sharing.auto_start = false;
        for folder in ["device-trust", "native-lan", "service-credentials"] {
            directory(&config.at(folder))?;
        }
        for relative in [
            "device-trust/identity.pk8",
            "device-trust/peers.json",
            "device-trust/pairing-password.json",
            "device-trust/virtual-displays.json",
            "native-lan/server-identity.json",
            "native-lan/authorized-clients.json",
        ] {
            let from = source.join(relative);
            if from.try_exists()? {
                copy(&from, &config.at(relative))?;
            }
        }
        book.services.retain(|service| service.host_enabled);
        for service in &mut book.services {
            let destination = config
                .at("service-credentials")
                .join(format!("{}-token", service.id));
            copy(&service.token_file, &destination)?;
            service.token_file = destination;
            if let Some(from) = &service.certificate {
                let destination = config
                    .at("service-credentials")
                    .join(format!("{}-certificate", service.id));
                copy(from, &destination)?;
                service.certificate = Some(destination);
            }
        }
        uu_core::device_book::Store::open(config.at("device-trust"))?.edit(|saved| {
            *saved = book;
            Ok(())
        })?;
        protect_tree(&config.data_dir)?;
    }
    // Stage and verify the complete version before interrupting an old host.
    // Keep both SCM registration and the manifest recoverable on normal errors.
    if before.is_some() {
        if let Some(reservation)=&idle {reservation.renew()?;}
        super::stop()?;
        if let Some(reservation)=&mut idle {reservation.armed=false;}
    }
    let mut created = false;
    let mut switched = false;
    let mut firewall_changes=None;
    let result = (|| -> Result<()> {
        let sharing=uu_core::device_book::Store::open(config.at("device-trust"))?.read()?.sharing;
        let old_program=previous.as_ref().map(|old|paths.binary_directory(old).join(old.cli_name()));
        let (report,changes)=uu_core::firewall::migrate(old_program.as_deref(),&destination.join(installed.cli_name()),(&sharing).into())?;
        eprintln!("{}",report.message());firewall_changes=Some(changes);
        paths.save_profile(profile.as_ref())?;
        if profile.is_some() { protect(&paths.root.join("active-profile.json"))?; }
        let (service, new) = registration(&paths, &installed)?;
        created = new;
        switched = true;
        configure_recovery(&service)?;
        configure_owner_control(&service, &installed)?;
        paths.save_manifest(&installed)?;
        protect(&paths.root.join("service.json"))?;
        // migrate above already prepared this exact program and port policy.
        // Avoid a second full NetSecurity pass while holding installation.
        super::start_registered()?;
        as_source_user(&installed.owner_sid,||uu_core::device_book::Store::open(source.join("device-trust"))?.edit(|book| {
            book.sharing.auto_start = false;
            Ok(())
        }))?;
        Ok(())
    })();
    if let Err(error) = result {
        let restored = (|| -> Result<()> {
            if switched && service_state()?.is_some() {
                super::stop()?;
            }
            paths.save_profile(previous_profile.as_ref())?;
            if let Some(previous) = &previous {
                if fs::read(paths.root.join("service.json")).ok()
                    != Some(serde_json::to_vec(previous)?)
                {
                    paths.save_manifest(previous)?;
                    protect(&paths.root.join("service.json"))?;
                }
                if before.is_some() {
                    let _ = registration(&paths, previous)?;
                }
            } else if switched && paths.root.join("service.json").try_exists()? {
                fs::remove_file(paths.root.join("service.json"))?;
            }
            if created && before.is_none() {
                let service = open_service(DELETE)?;
                winok(unsafe { DeleteService(service.0) })?;
            }
            let firewall_restore=firewall_changes.as_ref().map(|changes|changes.rollback()).transpose();
            let service_restore=if before==Some(SERVICE_RUNNING) {super::start_registered()} else {Ok(())};
            match (firewall_restore,service_restore) {
                (Ok(_),Ok(()))=>Ok(()),
                (Err(firewall),Ok(()))=>Err(firewall.context("原服务已恢复，防火墙精确补偿未完成")),
                (Ok(_),Err(service))=>Err(service),
                (Err(firewall),Err(service))=>Err(anyhow::anyhow!("防火墙补偿失败：{firewall:#}；原服务启动也失败：{service:#}")),
            }
        })();
        return match restored {
            Ok(()) => Err(error.context("后台安装更新失败，已恢复原服务状态")),
            Err(restore) => Err(anyhow::anyhow!(
                "后台安装更新失败：{error:#}；恢复原状态也失败：{restore:#}"
            )),
        };
    }
    Ok(())
}
fn service_state() -> Result<Option<u32>> {
    match status() {
        Ok(state) => Ok(Some(state)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error())
                == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
fn registration(paths: &Paths, installed: &Installed) -> Result<(ServiceHandle, bool)> {
    let manager = ServiceHandle(unsafe {
        OpenSCManagerW(
            ptr::null(),
            ptr::null(),
            SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT,
        )
    });
    ensure!(!manager.0.is_null(), "无法打开 Windows 服务管理器");
    let executable = paths.binary_directory(installed).join(installed.cli_name());
    let profile_arg = paths.profile_for(installed)?.map(|p| format!(" --profile {}", p.info.id)).unwrap_or_default();
    let command = wide(format!("\"{}\" service daemon{}", executable.display(), profile_arg));
    let name = wide(SERVICE_NAME);
    let service = unsafe {
        OpenServiceW(
            manager.0,
            name.as_ptr(),
            SERVICE_CHANGE_CONFIG | SERVICE_START | SERVICE_QUERY_STATUS | READ_CONTROL | WRITE_DAC,
        )
    };
    if service.is_null() {
        ensure!(
            unsafe { GetLastError() } == ERROR_SERVICE_DOES_NOT_EXIST,
            "无法读取现有后台服务配置"
        );
        let service = ServiceHandle(unsafe {
            CreateServiceW(
                manager.0,
                name.as_ptr(),
                wide("Eclipse Remote Host").as_ptr(),
                SERVICE_CHANGE_CONFIG | SERVICE_START | SERVICE_QUERY_STATUS | READ_CONTROL | WRITE_DAC,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        });
        ensure!(
            !service.0.is_null(),
            "无法注册 Windows 后台服务：{}",
            std::io::Error::last_os_error()
        );
        Ok((service, true))
    } else {
        let service = ServiceHandle(service);
        winok(unsafe {
            ChangeServiceConfigW(
                service.0,
                SERVICE_NO_CHANGE,
                SERVICE_AUTO_START,
                SERVICE_NO_CHANGE,
                command.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        })?;
        Ok((service, false))
    }
}

fn configure_recovery(service: &ServiceHandle) -> Result<()> {
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 1000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 15000,
        },
    ];
    let mut empty = wide("");
    let recovery = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86400,
        lpRebootMsg: empty.as_mut_ptr(),
        lpCommand: empty.as_mut_ptr(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    winok(unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            (&recovery as *const SERVICE_FAILURE_ACTIONSW).cast(),
        )
    })
    .context("设置后台服务异常恢复失败")?;
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    winok(unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            (&flag as *const SERVICE_FAILURE_ACTIONS_FLAG).cast(),
        )
    })
    .context("设置后台服务错误退出恢复失败")
}

pub fn import_plugins(source: PathBuf, defer_if_busy: bool) -> Result<()> {
    administrator_file_owner()?;
    let _lock = installation_lock()?;
    import_plugins_locked(source, defer_if_busy)
}
fn plugin_source_directory(path: &Path, required: bool) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // Plugins may have no private data yet, even when enabled. This is
        // independent of whether they declare optional files for import.
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("检查插件目录失败：{}", path.display())),
    };
    ensure!(meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "插件目录必须是普通目录：{}", path.display());
    Ok(())
}
fn import_plugins_locked(source: PathBuf, defer_if_busy: bool) -> Result<()> {
    require_data_profile(&source)?;
    let paths = Paths::discover()?;
    let installed = paths.manifest()?;
    let mut caller_session = 0;
    winok(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut caller_session) })?;
    ensure!(
        interactive_owner(caller_session)? == installed.owner_sid,
        "请在后台服务所属的 Windows 用户桌面中同步插件"
    );
    let source_program=std::env::current_exe()?.parent().context("missing application directory")?.to_owned();
    if defer_if_busy {
        // The UAC prompt and installation lock can outlive the GUI snapshot.
        let package = Package::read(&source_program)?;
        if !build_status()?.running_package(&package)
            || package.revision != installed.revision || package.build != installed.build {
            return Err(Superseded.into());
        }
    }
    let target_program=paths.binary_directory(&installed);
    let package:serde_json::Value=serde_json::from_slice(&regular(&target_program.join("version.json"),1024*1024)?)?;
    ensure!(package["plugin_sdk_id"].as_str()==Some(uu_plugin_sdk::SDK_ID),"请先更新后台服务程序，再同步匹配的插件");
    let config=Config{data_dir:source.clone(),state_dir:source.join("state"),signaling_host:String::new()};
    let preferences=uu_core::plugins::Preferences::load(&config)
        .with_context(|| format!("读取插件配置失败：{}", config.at(uu_core::plugins::Preferences::FILE).display()))?;
    // Disabled extensions do not participate in a service update. In
    // particular, an empty opt-in set must not surface SDK/discovery failures.
    let selected=if preferences.plugins.values().any(|p|p.enabled) {
        let found=uu_plugin_sdk::loader::discover(&source_program.join("plugins"));
        ensure!(found.errors.is_empty(),"插件清单无效：{}",found.errors.join("; "));
        found.installed
    }else{Vec::new()};
    let mut writes:Vec<(PathBuf,Vec<u8>)>=Vec::new();
    let mut directories=vec![target_program.join("plugins"),paths.runtime_config()?.at("plugins")];
    let mut total=0usize;
    for plugin in selected.into_iter().filter(|p|preferences.get(&p.manifest.id).enabled) {
        ensure!(plugin.compatible(),"插件 {} 与当前程序 SDK 不匹配",plugin.manifest.id);
        for (directory, required) in [(source.join("plugins"),false),(source.join("plugins").join(&plugin.manifest.id),false),
            (source_program.join("plugins"),true),(plugin.directory.clone(),true)] {
            plugin_source_directory(&directory, required).with_context(||format!("检查插件 {} 的同步来源失败",plugin.manifest.id))?;
        }
        let library=regular(&plugin.directory.join(&plugin.manifest.library),256*1024*1024)
            .with_context(||format!("读取插件 {} 的程序文件失败：{}",plugin.manifest.id,plugin.manifest.library))?;
        ensure!(hex::encode(Sha256::digest(&library))==plugin.manifest.library_sha256.to_ascii_lowercase(),"插件 {} 完整性校验失败",plugin.manifest.id);
        let program=target_program.join("plugins").join(&plugin.manifest.id);
        let data=paths.runtime_config()?.at("plugins").join(&plugin.manifest.id);
        directories.extend([program.clone(),data.clone()]);
        total=total.checked_add(library.len()).context("plugin import size overflow")?;
        ensure!(total<=512*1024*1024,"插件同步超过 512 MiB");
        writes.push((program.join(&plugin.manifest.library),library));
        writes.push((program.join("plugin.json"),serde_json::to_vec_pretty(&plugin.manifest)?));
        for relative in &plugin.manifest.data_files {
            let from=source.join("plugins").join(&plugin.manifest.id).join(relative);
            if from.try_exists().with_context(|| format!("检查插件数据文件失败：{}", from.display()))? {
                let bytes=regular(&from,1024*1024)?;
                total+=bytes.len();
                ensure!(total<=512*1024*1024,"插件同步超过 512 MiB");
                writes.push((data.join(relative),bytes));
            }
        }
    }
    writes.push((paths.runtime_config()?.at(uu_core::plugins::Preferences::FILE),serde_json::to_vec_pretty(&preferences)?));
    // Validate every source before stopping a running host. Preserve old files
    // so a failed synchronization can restore its exact previous contents.
    let before = writes.iter().map(|(path, _)| {
        let previous = if path.try_exists().with_context(|| format!("检查已部署的插件文件失败：{}", path.display()))? {
            Some(regular(path,256*1024*1024)?)
        } else { None };
        Ok((path.clone(), previous))
    }).collect::<Result<Vec<_>>>()?;
    if writes.iter().zip(&before).all(|((_,planned),(_,previous))|previous.as_ref()==Some(planned)) {
        return Ok(());
    }
    let was_running = status()? == SERVICE_RUNNING;
    if defer_if_busy && !was_running { return Err(Superseded.into()); }
    if was_running {
        let mut idle = if defer_if_busy {
            Some(IdleReservation::acquire(paths.active_profile()?.as_ref())?)
        } else { None };
        super::stop()?;
        if let Some(idle) = &mut idle { idle.armed = false; }
    }
    let result = (|| -> Result<()> {
        for path in directories {directory(&path)?;}
        for (path,bytes) in &writes {
            uu_core::plugin_backend::write_private_file(path,bytes)
                .with_context(|| format!("写入后台插件文件失败：{}", path.display()))?;
            protect(path)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for (path,bytes) in before.into_iter().rev() {
            if let Some(bytes)=bytes {uu_core::plugin_backend::write_private_file(&path,&bytes)?;protect(&path)?;}else if path.try_exists()? {fs::remove_file(path)?;}
        }
    }
    if was_running {
        super::start()?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires an elevated Windows token; exercises only a disposable directory"]
    fn protects_and_revalidates_service_paths_beyond_max_path() {
        administrator_file_owner().unwrap();
        let root = std::env::temp_dir().join(format!("eclipse-long-acl-{}", uuid::Uuid::new_v4()));
        directory(&root).unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }
        let _fixture = Fixture(root.clone());
        let first = root.join("version-".repeat(14));
        let second = first.join("diagnostics-".repeat(14));
        directory(&first).unwrap();
        directory(&second).unwrap();
        let log = second.join("eclipse-transport-generated.jsonl");
        assert!(wide(log.as_os_str()).len() > 260);
        fs::write(&log, b"generated diagnostic").unwrap();
        protect_tree(&root).unwrap();
        protect_tree(&root).unwrap();
        assert_eq!(fs::read(&log).unwrap(), b"generated diagnostic");
    }

    #[test]
    #[ignore = "requires an elevated Windows token; exercises only a disposable directory"]
    fn version_manifest_is_readable_by_ordinary_owner_but_not_writable() {
        administrator_file_owner().unwrap();
        let owner = process_user(unsafe { GetCurrentProcess() }).unwrap();
        let root = std::env::temp_dir().join(format!("eclipse-manifest-acl-{}", uuid::Uuid::new_v4()));
        service_directory(&root).unwrap();
        let versions = root.join("versions");
        service_directory(&versions).unwrap();
        let version_dir = versions.join(format!("{}-{}", "a".repeat(40), "b".repeat(64)));
        service_directory(&version_dir).unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _fixture = Fixture(root.clone());
        let manifest = version_dir.join("version.json");
        let cli = version_dir.join("eclipse-cli.exe");
        fs::write(&manifest, b"generated service version").unwrap();
        fs::write(&cli, b"generated service executable").unwrap();
        let plugins = version_dir.join("plugins");
        directory(&plugins).unwrap();
        let nested = plugins.join("version.json");
        fs::write(&nested, b"private plugin data").unwrap();
        protect_service_tree(&version_dir).unwrap();
        verify_acl(&wide(version_dir.as_os_str()), AclKind::ServiceDirectory).unwrap();
        verify_acl(&wide(manifest.as_os_str()), AclKind::ServiceManifest).unwrap();
        verify_acl(&wide(cli.as_os_str()), AclKind::Protected).unwrap();
        assert_eq!(
            as_source_user(&owner, || Ok(fs::read(&manifest)?)).unwrap(),
            b"generated service version"
        );
        // The owner can traverse to the exact manifest path but cannot list the
        // version directory, read or execute service binaries, or alter metadata.
        assert!(as_source_user(&owner, || {
            fs::read_dir(&version_dir)?;
            Ok::<_, anyhow::Error>(())
        })
        .is_err());
        assert!(as_source_user(&owner, || Ok(fs::read(&cli)?)).is_err());
        assert!(as_source_user(&owner, || Ok(fs::read(&nested)?)).is_err());
        verify_acl(&wide(plugins.as_os_str()), AclKind::Protected).unwrap();
        verify_acl(&wide(nested.as_os_str()), AclKind::Protected).unwrap();
        assert!(as_source_user(&owner, || {
            fs::write(&manifest, b"changed")?;
            Ok::<_, anyhow::Error>(())
        })
        .is_err());
        // Reapplying the tree ACL must remain idempotent.
        protect_service_tree(&version_dir).unwrap();
        verify_acl(&wide(manifest.as_os_str()), AclKind::ServiceManifest).unwrap();
    }

    #[test]
    fn plugin_sync_allows_missing_private_data_but_requires_program_directories() {
        let root=std::env::temp_dir().join(format!("eclipse-plugin-sync-{}",uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let missing=root.join("not-created-yet");
        assert!(plugin_source_directory(&missing,false).is_ok());
        assert!(plugin_source_directory(&missing,true).is_err());
        assert!(!missing.exists(),"preflight must not create private data directories");
        fs::write(root.join("file"),b"not a directory").unwrap();
        assert!(plugin_source_directory(&root.join("file"),false).is_err());
        assert!(plugin_source_directory(&root,true).is_ok());
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn service_and_unassigned_sessions_cannot_supply_an_installation_owner() {
        assert!(interactive_owner(0).is_err());
        assert!(interactive_owner(u32::MAX).is_err());
    }
    #[test]
    #[ignore = "explicit logged-in desktop fixture; validates identity without changing services or configuration"]
    fn installation_owner_comes_from_the_callers_interactive_desktop() {
        let expected_session: u32 = std::env::var("ECLIPSE_TEST_INSTALL_SESSION").expect("explicit session ID").parse().unwrap();
        let expected_owner = std::env::var("ECLIPSE_TEST_INSTALL_OWNER").expect("explicit desktop owner SID");
        let mut session = 0;
        winok(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }).unwrap();
        assert_eq!(session, expected_session);
        assert_eq!(interactive_owner(session).unwrap(), expected_owner);
        if std::env::var_os("ECLIPSE_TEST_INSTALL_RDP").is_some() {
            assert_ne!(session, unsafe { WTSGetActiveConsoleSessionId() });
        }
    }
    #[test]
    fn installation_wait_and_supersession_are_normal_helper_results() {
        use uu_core::service_admin::deployment::*;
        assert_eq!(deferred_exit_code(&InstallationPending.into(), false), Some(DEFERRED_INSTALLATION));
        assert_eq!(deferred_exit_code(&Superseded.into(), true), Some(SUPERSEDED));
        assert_eq!(deferred_exit_code(&Superseded.into(), false), None);
        assert_eq!(deferred_exit_code(&DeferredBusy.into(), true), Some(DEFERRED_HOST));
        assert_eq!(deferred_exit_code(&anyhow::anyhow!("generated validation failure"), true), None);
    }
    #[test]
    fn explicit_update_can_restart_its_profile_but_background_update_and_switch_wait_for_idle() {
        assert!(!needs_idle(Some("a"), Some("a"), false));
        assert!(!needs_idle(None, None, false));
        assert!(needs_idle(Some("a"), Some("a"), true));
        assert!(needs_idle(None, None, true));
        assert!(needs_idle(Some("a"), Some("b"), false));
        assert!(needs_idle(None, Some("a"), false));
        assert!(needs_idle(Some("a"), None, false));
    }
    #[test]
    #[ignore="explicit elevated console-user fixture; no SCM or real configuration changes"]
    fn elevated_profile_import_cannot_read_administrator_only_source_files() {
        require_administrator().unwrap();
        let owner=process_user(unsafe{GetCurrentProcess()}).unwrap();assert_ne!(owner,"S-1-5-18");
        let data=PathBuf::from(std::env::var_os("ECLIPSE_IMPORT_TEST_DATA").expect("explicit disposable user fixture"));
        assert!(data.is_absolute()&&data.join("fixture-marker").is_file());
        let root=Paths::discover().unwrap().root.with_file_name(format!("EclipseImportTest-{}",uuid::Uuid::new_v4()));
        directory(&root).unwrap();
        struct Fixture(PathBuf);impl Drop for Fixture{fn drop(&mut self){let _=fs::remove_dir_all(&self.0);}}
        let _fixture=Fixture(root.clone());
        fs::write(root.join("protected"),b"administrator fixture").unwrap();protect(&root.join("protected")).unwrap();
        fs::write(data.join("ordinary"),b"owner fixture").unwrap();
        assert_eq!(as_source_user(&owner,||Ok(fs::read(data.join("ordinary"))?)).unwrap(),b"owner fixture");
        assert!(as_source_user(&owner,||Ok(fs::read(root.join("protected"))?)).is_err());
        assert_eq!(fs::read(root.join("protected")).unwrap(),b"administrator fixture");
        let mut token=ptr::null_mut();
        assert_eq!(unsafe{OpenThreadToken(GetCurrentThread(),TOKEN_QUERY,1,&mut token)},0);
        assert_eq!(std::io::Error::last_os_error().raw_os_error(),Some(ERROR_NO_TOKEN as i32));
    }
    use uu_core::{
        device_trust::{Permissions, TrustStore},
        host_admin,
        service_admin::{self, Request, Response},
    };

    struct Fixture {
        paths: Paths,
        source: PathBuf,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if status().is_ok() {
                let _ = super::super::stop();
            }
            if let Ok(service) = open_service(DELETE) {
                unsafe {
                    DeleteService(service.0);
                }
            }
            // Do not remove configuration if a failed stop left our child alive.
            if !matches!(status(), Ok(SERVICE_RUNNING) | Ok(SERVICE_STOP_PENDING)) {
                for _ in 0..40 {
                    match fs::remove_dir_all(&self.paths.programs) {
                        Ok(()) => break,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
                let _ = fs::remove_dir_all(&self.paths.root);
            }
            let _ = fs::remove_dir_all(&self.source);
        }
    }
    async fn inspect() -> Response {
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let reason = match service_admin::windows::request(Request::Status).await {
                Ok(response @ Response::Status { .. }) => return response,
                Ok(Response::Error { message }) => message,
                Ok(_) => "unexpected management response".into(),
                Err(error) => format!("{error:#}"),
            };
            assert!(
                Instant::now() < deadline,
                "owned background host did not become manageable: {reason}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires an elevated Windows console owner, a verified package, and completely absent service directories; never captures desktop pixels"]
    async fn protected_service_migrates_authorization_restarts_and_releases_owned_child() {
        administrator_file_owner().unwrap();
        assert_eq!(
            interactive_owner(unsafe { WTSGetActiveConsoleSessionId() }).unwrap(),
            process_user(unsafe { GetCurrentProcess() }).unwrap(),
            "fixture requires the logged-in console owner's identity"
        );
        let _lock = installation_lock().unwrap();
        let paths = Paths::discover().unwrap();
        assert!(
            !paths.root.try_exists().unwrap() && !paths.programs.try_exists().unwrap(),
            "refuse to touch an existing installation"
        );
        let manager =
            ServiceHandle(unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) });
        assert!(!manager.0.is_null());
        let service =
            unsafe { OpenServiceW(manager.0, wide(SERVICE_NAME).as_ptr(), SERVICE_QUERY_STATUS) };
        assert!(service.is_null(), "refuse to touch an existing service");
        assert_eq!(unsafe { GetLastError() }, ERROR_SERVICE_DOES_NOT_EXIST);
        let package = PathBuf::from(
            std::env::var_os("ECLIPSE_SERVICE_TEST_PACKAGE")
                .expect("explicit verified fixture package is required"),
        );
        assert!(package.join("version.json").is_file());
        let source =
            std::env::temp_dir().join(format!("eclipse-owned-service-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&source).unwrap();
        let fixture = Fixture { paths, source };
        // A same-name pipe owned by an administrator is still not the service.
        // Verify that no pairing code is written before server identity checks.
        let mut fake = pipe(true).unwrap();
        let fake = tokio::spawn(async move {
            fake.connect().await.unwrap();
            let mut bytes = [0u8; 4];
            tokio::time::timeout(
                Duration::from_secs(2),
                tokio::io::AsyncReadExt::read(&mut fake, &mut bytes),
            )
            .await
            .unwrap()
            .unwrap()
        });
        assert!(service_admin::windows::request(Request::Approve {
            id: "generated".into(),
            code: "12345678".into(),
            permissions: Permissions::VIEW
        })
        .await
        .is_err());
        assert_eq!(
            fake.await.unwrap(),
            0,
            "unverified local server received a pairing code"
        );
        let source_data = fixture.source.join("data");
        fs::create_dir(&source_data).unwrap();
        let trust = TrustStore::open(source_data.join("device-trust")).unwrap();
        let controller = TrustStore::open(fixture.source.join("controller"))
            .unwrap()
            .card("Generated controller");
        trust
            .authorize(controller.clone(), Permissions::VIEW)
            .unwrap();
        let identity = trust.card("Generated host").id();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let discovery = udp.local_addr().unwrap().port();
        drop((tcp, udp));
        let store = uu_core::device_book::Store::open(source_data.join("device-trust")).unwrap();
        store
            .edit(|book| {
                book.sharing.name = "Generated background fixture".into();
                book.sharing.monitor = "eclipse-owned-no-capture".into();
                book.sharing.service_port = port;
                book.sharing.discovery_port = discovery;
                book.sharing.ip_enabled = true;
                book.sharing.plugin_services.clear();
                book.sharing.control = false;
                book.sharing.audio = false;
                book.sharing.clipboard = false;
                book.sharing.auto_start = true;
                Ok(())
            })
            .unwrap();
        install_from(source_data.clone(), package.clone(), false).unwrap();
        let Response::Status { snapshot, .. } = inspect().await else {
            unreachable!()
        };
        assert!(snapshot.server.as_ref().unwrap().active.monitor == "eclipse-owned-no-capture");
        let protected = fixture.paths.config();
        let protected_trust = TrustStore::open(protected.at("device-trust")).unwrap();
        assert_eq!(protected_trust.card("Generated host").id(), identity);
        assert_eq!(
            protected_trust
                .peer(&controller.id())
                .unwrap()
                .unwrap()
                .inbound,
            Some(Permissions::VIEW)
        );
        assert!(!store.read().unwrap().sharing.auto_start);
        // Exercise a real OS activation failure after the protected manifest
        // and SCM command have changed, rather than a validation-only failure.
        let prior_manifest = fs::read(fixture.paths.root.join("service.json")).unwrap();
        let invalid_package = fixture.source.join("invalid-executable-package");
        fs::create_dir(&invalid_package).unwrap();
        let original:serde_json::Value=serde_json::from_slice(&fs::read(package.join("version.json")).unwrap()).unwrap();
        for name in uu_core::service_admin::package::executable_files(&original).unwrap() {
            fs::copy(package.join(name), invalid_package.join(name)).unwrap();
        }
        let invalid_bytes = b"owned fixture: intentionally invalid Windows executable";
        fs::write(invalid_package.join("eclipse-cli.exe"), invalid_bytes).unwrap();
        let mut invalid: serde_json::Value =
            serde_json::from_slice(&fs::read(package.join("version.json")).unwrap()).unwrap();
        invalid["source_commit"] = "1111111111111111111111111111111111111111".into();
        invalid["sha256"]["eclipse-cli.exe"] = hex::encode(Sha256::digest(invalid_bytes)).into();
        fs::write(
            invalid_package.join("version.json"),
            serde_json::to_vec(&invalid).unwrap(),
        )
        .unwrap();
        store
            .edit(|book| {
                book.sharing.auto_start = true;
                Ok(())
            })
            .unwrap();
        let error = install_from(source_data.clone(), invalid_package, false).unwrap_err();
        assert!(
            format!("{error:#}").contains("已恢复原服务状态"),
            "{error:#}"
        );
        assert_eq!(
            fs::read(fixture.paths.root.join("service.json")).unwrap(),
            prior_manifest
        );
        assert!(
            store.read().unwrap().sharing.auto_start,
            "failed activation changed the source profile"
        );
        let _ = inspect().await;
        install_from(source_data.clone(), package, false).unwrap();
        assert!(
            !store.read().unwrap().sharing.auto_start,
            "successful upgrades must disable frontend auto-start too"
        );
        let _ = inspect().await;
        super::super::supervisor::system_probe::run(&fixture.paths).unwrap();
        let _ = inspect().await;
        for path in [
            protected.at("device-trust/identity.pk8"),
            protected.at("device-trust/peers.json"),
            protected.at("device-trust/connections.yaml"),
        ] {
            verify_acl(&wide(path.as_os_str()), AclKind::Protected).unwrap();
        }
        // The client verifies both the System token and exact installed binary.
        use std::os::windows::io::AsRawHandle;
        let client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(PIPE_NAME)
            .unwrap();
        let mut pid = 0;
        winok(unsafe {
            windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(
                client.as_raw_handle() as _,
                &mut pid,
            )
        })
        .unwrap();
        drop(client);
        let process = Handle(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION
                    | windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE,
                0,
                pid,
            )
        });
        assert!(!process.0.is_null());
        let mut session = 0;
        winok(unsafe { ProcessIdToSessionId(pid, &mut session) }).unwrap();
        assert_eq!(session, unsafe { WTSGetActiveConsoleSessionId() });
        assert_eq!(process_user(process.0).unwrap(), "S-1-5-18");
        let server = snapshot.server.unwrap();
        let mut next = server.saved.clone();
        next.name = "Generated renamed fixture".into();
        let response = service_admin::windows::request(Request::Admin {
            request: host_admin::Request::Save {
                revision: server.revision,
                settings: next.clone(),
                restart: false,
            },
        })
        .await
        .unwrap();
        assert!(matches!(
            response,
            Response::Admin {
                response: host_admin::Response::Saved { restart: false }
            }
        ));
        let Response::Status { snapshot, .. } = inspect().await else {
            unreachable!()
        };
        let server = snapshot.server.unwrap();
        assert_ne!(server.active.name, next.name);
        assert_eq!(server.saved.name, next.name);
        service_admin::windows::request(Request::Restart)
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let Response::Status { snapshot, .. } = inspect().await else {
                unreachable!()
            };
            if snapshot.server.unwrap().active.name == next.name {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            unsafe { WaitForSingleObject(process.0, 0) },
            WAIT_TIMEOUT,
            "configuration restart retains its supervised process"
        );
        super::super::stop().unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            status().unwrap(),
            SERVICE_STOPPED,
            "an explicit stop must not trigger recovery"
        );
        assert_eq!(
            unsafe { WaitForSingleObject(process.0, 2000) },
            WAIT_OBJECT_0
        );
        let _port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        assert_eq!(
            uu_core::device_book::Store::open(protected.at("device-trust"))
                .unwrap()
                .read()
                .unwrap()
                .sharing
                .name,
            next.name
        );
        drop(fixture);
        assert!(!Paths::discover().unwrap().root.exists());
        assert!(!Paths::discover().unwrap().programs.exists());
        assert!(status().is_err());
        println!("owned System console host, protected ACLs, identity and authorization migration, failed activation rollback, successful upgrade, saved-only change, live restart, child stop and port release passed; desktop pixels were never captured");
    }
}

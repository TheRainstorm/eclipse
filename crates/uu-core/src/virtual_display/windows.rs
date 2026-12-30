//! Original Windows CCD/SetupAPI adapter. No Sunshine implementation is copied.
//! Driver pipe commands are never used. Idle capacity preparation owns its
//! separate signed-package/configuration transaction through SetupAPI.

use super::*;
use std::{
    collections::{BTreeSet, HashSet},
    mem::{size_of, size_of_val, zeroed},
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::{
    core::GUID,
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, Display::*},
        Foundation::{
            CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS,
            HANDLE, INVALID_HANDLE_VALUE, LUID, POINTL, WAIT_ABANDONED, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        Graphics::Gdi::{DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE,
            DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_BOOT, DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_PATH,
            DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SECURITY_ATTRIBUTES,
        },
        System::Threading::{
            CreateMutexExW, ReleaseMutex, WaitForSingleObject, MUTEX_MODIFY_STATE,
        },
    },
};

#[path = "color_windows.rs"]
mod color_api;
#[path = "driver_download_windows.rs"]
mod driver_download;
#[path = "provision_windows.rs"]
pub(super) mod provision;
#[path = "demand_windows.rs"]
mod demand;

#[derive(Default)]
pub(super) struct Windows { scope:Mutex<Option<(String,BTreeSet<TargetKey>)>> }

pub(super) struct MutationLock(HANDLE);
impl MutationLock {
    fn acquire() -> Result<Self> {
        Self::acquire_named("Global\\EclipseVirtualDisplayManager.v2", 5_000)
    }
    pub(super) fn acquire_named(name: &str, timeout: u32) -> Result<Self> {
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let sddl: Vec<_> = super::ownership_windows::MUTEX_SECURITY
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(error("virtual display mutex security", unsafe {
                GetLastError()
            }));
        }
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let handle = unsafe {
            CreateMutexExW(
                &security,
                name.as_ptr(),
                0,
                0x0010_0000 | MUTEX_MODIFY_STATE,
            )
        };
        let create_error = unsafe { GetLastError() };
        unsafe {
            LocalFree(descriptor);
        }
        if handle.is_null() {
            return Err(error("CreateMutexExW(virtual displays)", create_error));
        }
        // Installation can wait for UMDF startup. A contending process fails
        // closed after a bounded wait rather than mutating a stale inventory.
        let state = unsafe { WaitForSingleObject(handle, timeout) };
        if state == WAIT_OBJECT_0 || state == WAIT_ABANDONED {
            return Ok(Self(handle));
        }
        unsafe {
            CloseHandle(handle);
        }
        if state == WAIT_TIMEOUT {
            return Err(Error::Platform(
                "virtual display manager is busy; retry after the current operation".into(),
            ));
        }
        Err(error("waiting for the virtual display owner mutex", state))
    }
}
impl Drop for MutationLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0);
            CloseHandle(self.0);
        }
    }
}

pub(super) fn worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    // A GUI thread already owns HWNDs and cannot switch desktops. The service
    // also needs to bind to its authorized interactive desktop, not Session 0.
    std::thread::Builder::new()
        .name("eclipse-virtual-display".into())
        .spawn(move || {
            uu_input::windows_desktop::sync_input_desktop()
                .map_err(|error| Error::Platform(error.to_string()))?;
            let _coordinates = uu_input::windows_desktop::PhysicalCoordinates::enter()
                .map_err(|error| Error::Platform(error.to_string()))?;
            let _serialized = MutationLock::acquire()?;
            Ok(f())
        })
        .map_err(|error| Error::Platform(error.to_string()))?
        .join()
        .map_err(|_| Error::Platform("virtual display worker panicked".into()))?
}

// Capacity admission borrows a host activity checkpoint. Join a scoped worker
// before returning so that the callback cannot outlive its Manager/host gates.
fn scoped_worker<T: Send>(f: impl FnOnce() -> T + Send) -> Result<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("eclipse-vdd-capacity".into())
            .spawn_scoped(scope, move || {
                uu_input::windows_desktop::sync_input_desktop()
                    .map_err(|e| Error::Platform(e.to_string()))?;
                let _coordinates = uu_input::windows_desktop::PhysicalCoordinates::enter()
                    .map_err(|e| Error::Platform(e.to_string()))?;
                let _serialized = MutationLock::acquire()?;
                Ok(f())
            })
            .map_err(|e| Error::Platform(e.to_string()))?
            .join()
            .map_err(|_| Error::Platform("capacity worker panicked".into()))?
    })
}

impl Windows {
    fn configure(&self, key: &TargetKey, spec: Spec, creation: bool) -> std::result::Result<Target, ActivationFailure> {
        let failure = |error: Error| ActivationFailure { message: error.to_string(), activated: false };
        let (scope, _) = self.demand_scope().map_err(failure)?;
        scoped_worker(|| configure_owned_mode(&scope, key, spec, creation)).map_err(failure)?
    }

    fn demand_scope(&self) -> Result<(String, BTreeSet<TargetKey>)> {
        let mut scope = self.scope.lock().map_err(|_| Error::Platform("display owner is poisoned".into()))?;
        if let Some(scope) = scope.as_ref() {
            return Ok(scope.clone());
        }
        let directory = crate::Config::from_env().map_err(|error| Error::Platform(error.to_string()))?.at("device-trust");
        let id = crate::service_profile::directory_key(&directory).map_err(|error| Error::Platform(error.to_string()))?;
        let current = (id, BTreeSet::new());
        *scope = Some(current.clone());
        Ok(current)
    }
}

impl Backend for Windows {
    fn on_demand(&self) -> bool { true }
    fn supports_replace(&self) -> bool { true }
    fn allocate_replacing(
        &self,
        id: LeaseId,
        name: &str,
        spec: Spec,
        target_source: &str,
        existing: &[(TargetKey, Spec)],
    ) -> Result<ReplacedAllocation> {
        if !scoped_worker(demand::prepared)?? {
            self.prepare_on_demand(None)?;
        }
        let (scope, saved) = self.demand_scope()?;
        scoped_worker(|| {
            demand::create_replacing_physical(&scope, id, &saved, name, spec, target_source, existing)
        })?
    }
    fn deactivate_restoring(&self, key: &TargetKey) -> Result<Option<String>> {
        let (scope, _) = self.demand_scope()?;
        let key = key.clone();
        worker(move || demand::remove_restoring(&scope, &key))?
    }
    fn configure_store(&self, directory:&std::path::Path, saved:&[TargetKey], retained:&[LeaseId]) -> Result<()> {
        let scope=crate::service_profile::directory_key(directory).map_err(|e|Error::Platform(e.to_string()))?;
        *self.scope.lock().map_err(|_|Error::Platform("display owner is poisoned".into()))? = Some((scope.clone(),saved.iter().cloned().collect()));
        if crate::service_admin::windows::require_administrator().is_ok() {
            scoped_worker(move||demand::reconcile_owner(&scope,&retained.iter().map(|id|id.0).collect()))??;
            if let Err(error)=scoped_worker(demand::retire_idle_pool)? {tracing::warn!(%error,"legacy virtual display pool cleanup is waiting for its owner");}
        }
        Ok(())
    }
    fn prepare_on_demand(&self, package:Option<&[(String,Vec<u8>)]>) -> Result<()> {
        scoped_worker(demand::recover_uninstalled_legacy)??;
        if package.is_none() && scoped_worker(demand::prepared)?? { return Ok(()); }
        let owned;
        let package = if let Some(package) = package { package } else {
            owned = driver_download::download().map_err(|e|Error::Platform(e.message))?;
            &owned
        };
        scoped_worker(|| demand::prepare(package))?
    }
    fn check_driver_reinstall(&self, captures: &[(String, Option<String>)]) -> Result<()> {
        let (scope, _) = self.demand_scope()?;
        scoped_worker(|| demand::check_reinstall(&scope, captures))?
    }
    fn reinstall_driver(&self, package: &[(String, Vec<u8>)]) -> Result<()> {
        let (scope, _) = self.demand_scope()?;
        scoped_worker(|| demand::reinstall(&scope, package))?
    }
    fn allocation_configures_mode(&self)->bool {true}
    fn check_missing_target(&self, id: LeaseId, key: &TargetKey) -> Result<()> {
        let (scope, _) = self.demand_scope()?;
        scoped_worker(|| demand::check_missing_target(&scope, id, key))?
    }
    fn adopt_existing(&self, id: LeaseId) -> Result<Option<(Target, Box<dyn Claim>)>> {
        let (scope, _) = self.demand_scope()?;
        scoped_worker(|| demand::adopt_ready(&scope, id))?
    }
    fn allocate_configured(&self,id:LeaseId,name:&str,spec:Spec,position:Option<Position>,existing:&[(TargetKey,Spec)])->Result<Option<(Target,Box<dyn Claim>)>> {
        if !scoped_worker(demand::prepared)?? {self.prepare_on_demand(None)?;}
        let (scope,saved) = self.demand_scope()?;
        scoped_worker(||demand::create_configured(&scope,id,&saved,name,spec,position,existing)).map(|value|value.map(Some))?
    }
    fn allocate_headless(&self, id: LeaseId, name: &str, spec: Spec) -> Result<Option<(Target, Box<dyn Claim>)>> {
        if !self.preparation_authorized() {
            return Ok(None);
        }
        scoped_worker(|| {
            // The same desktop binding and global mutation lock cover the
            // headless observation and allocation. A forced, monitorless
            // placeholder has already been stripped by query().
            let topology = match query(QDC_ONLY_ACTIVE_PATHS) {
                Ok(topology) => topology,
                Err(error) => {
                    tracing::debug!(%error, "desktop topology could not establish headless state");
                    return Ok(None);
                }
            };
            if !topology.paths.is_empty() {
                return Ok(None);
            }
            if !demand::prepared()? {
                return Err(Error::DriverMissing);
            }
            let (scope, saved) = self.demand_scope()?;
            demand::create_configured(&scope, id, &saved, name, spec, None, &[]).map(Some)
        })?
    }
    fn position(&self,key:&TargetKey)->Result<Option<Position>> {
        worker({let key=key.clone();move||position_of(&query(QDC_ONLY_ACTIVE_PATHS)?,&key)})?
    }
    fn rename(&self,key:&TargetKey,name:&str)->Result<()> {
        let (scope, _) = self.demand_scope()?;
        scoped_worker(||demand::rename(&scope,key,name))?
    }
    fn recover(&self) -> Result<()> {
        Ok(())
    }
    fn preparation_authorized(&self) -> bool {
        crate::service_admin::windows::require_administrator().is_ok()
    }
    fn preparation_observation(&self) -> Result<Option<preparation::Observation>> {
        Ok(None)
    }
    fn download_capacity_driver(&self) -> preparation::Result<Vec<(String, Vec<u8>)>> {
        driver_download::download()
    }
    fn prepare_capacity(
        &self,
        minimum: u32,
        package: Option<&[(String, Vec<u8>)]>,
        checkpoint: &(dyn Fn() -> preparation::Result<()> + Sync),
    ) -> preparation::Result<()> {
        scoped_worker(|| provision::capacity::prepare(minimum, package, checkpoint))
            .map_err(|error| preparation::Failure::unchanged(error.to_string()))?
    }
    fn recover_capacity(
        &self,
        checkpoint: &(dyn Fn() -> preparation::Result<()> + Sync),
    ) -> preparation::Result<()> {
        scoped_worker(|| provision::capacity::recover(checkpoint))
            .map_err(|error| preparation::Failure::pending(error.to_string()))?
    }
    fn claim(&self, key: &TargetKey) -> Result<Box<dyn Claim>> {
        super::ownership_windows::claim(key)
    }
    fn is_claimed(&self, key: &TargetKey) -> Result<bool> {
        super::ownership_windows::is_claimed(key)
    }
    fn provision(&self) -> Result<()> {
        worker(provision::prepare)?
    }
    fn inventory(&self) -> Result<Inventory> {
        if crate::service_admin::windows::require_administrator().is_err() {return Ok(Inventory{supported:true,driver_present:false,targets:Vec::new(),explanation:Some("administrator permission is required to inspect virtual display devices".into())});}
        let scope=self.scope.lock().map_err(|_|Error::Platform("display owner is poisoned".into()))?.as_ref().map(|(id,_)|id.clone());
        worker(move||demand::inventory(scope.as_deref()))?
    }
    fn activate(&self, key: &TargetKey, spec: Spec) -> std::result::Result<Target, ActivationFailure> {
        self.configure(key, spec, true)
    }
    fn deactivate(&self, key: &TargetKey) -> Result<()> {
        let (scope, _) = self.demand_scope()?;
        let key = key.clone();
        worker(move || demand::remove(&scope, &key))?
    }
    fn reconfigure(&self, key: &TargetKey, spec: Spec) -> std::result::Result<Target, ActivationFailure> {
        self.configure(key, spec, false)
    }
    fn prepare(&self, key: &TargetKey) -> Result<()> {
        let (scope, _) = self.demand_scope()?;
        scoped_worker(|| {
            if !demand::owned_keys(&scope)?.contains(key) { return Err(Error::DeviceOwnershipChanged); }
            deactivate_checked(key, true)
        })?
    }
}

fn error(operation: &str, code: u32) -> Error {
    Error::Platform(format!("{operation}: Windows error {code}"))
}
fn text(value: &[u16]) -> String {
    String::from_utf16_lossy(&value[..value.iter().position(|v| *v == 0).unwrap_or(value.len())])
}
fn adapter(value: LUID) -> (u32, i32) {
    (value.LowPart, value.HighPart)
}
fn header<T>(kind: i32, adapter_id: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size_of::<T>() as u32,
        adapterId: adapter_id,
        id,
    }
}
fn get_info<T>(value: &mut T) -> Result<()> {
    let code = unsafe { DisplayConfigGetDeviceInfo((value as *mut T).cast()) };
    if code == 0 {
        Ok(())
    } else {
        Err(error("DisplayConfigGetDeviceInfo", code as u32))
    }
}

struct DeviceSet(HDEVINFO);
impl DeviceSet {
    fn displays() -> Result<Self> {
        let class = GUID {
            data1: 0x4d36e968,
            data2: 0xe325,
            data3: 0x11ce,
            data4: [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
        };
        let handle = unsafe { SetupDiGetClassDevsW(&class, null(), null_mut(), DIGCF_PRESENT) };
        if handle == INVALID_HANDLE_VALUE as isize {
            Err(error("SetupDiGetClassDevsW", unsafe { GetLastError() }))
        } else {
            Ok(Self(handle))
        }
    }
    fn instance(&self, device: &SP_DEVINFO_DATA) -> Result<String> {
        let mut buffer = [0u16; 512];
        if unsafe {
            SetupDiGetDeviceInstanceIdW(
                self.0,
                device,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                null_mut(),
            )
        } == 0
        {
            return Err(error("SetupDiGetDeviceInstanceIdW", unsafe {
                GetLastError()
            }));
        }
        Ok(text(&buffer).to_ascii_lowercase())
    }
    fn supported_instances(&self) -> Result<HashSet<String>> {
        let mut result = HashSet::new();
        for index in 0..4096 {
            let mut device: SP_DEVINFO_DATA = unsafe { zeroed() };
            device.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
            if unsafe { SetupDiEnumDeviceInfo(self.0, index, &mut device) } == 0 {
                let code = unsafe { GetLastError() };
                if code == ERROR_NO_MORE_ITEMS {
                    return Ok(result);
                }
                return Err(error("SetupDiEnumDeviceInfo", code));
            }
            let mut buffer = [0u16; 2048];
            if unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    self.0,
                    &device,
                    SPDRP_HARDWAREID,
                    null_mut(),
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer) as u32,
                    null_mut(),
                )
            } == 0
            {
                continue;
            }
            // Exact hardware IDs, never a friendly-name substring such as
            // "Virtual" (which would also claim GameViewer and other drivers).
            let known = buffer
                .split(|v| *v == 0)
                .filter(|part| !part.is_empty())
                .any(|part| {
                    matches!(
                        String::from_utf16_lossy(part).to_ascii_lowercase().as_str(),
                        "root\\mttvdd" | "mttvdd" | "root\\zakovdd" | "zakovdd"
                    )
                });
            if known {
                result.insert(self.instance(&device)?);
            }
        }
        Err(Error::Platform("too many display adapter devices".into()))
    }
    fn interface_instance(&self, path: &[u16]) -> Result<String> {
        let mut interface: SP_DEVICE_INTERFACE_DATA = unsafe { zeroed() };
        interface.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        if unsafe { SetupDiOpenDeviceInterfaceW(self.0, path.as_ptr(), 0, &mut interface) } == 0 {
            return Err(error("SetupDiOpenDeviceInterfaceW", unsafe {
                GetLastError()
            }));
        }
        let mut required = 0;
        unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                self.0,
                &interface,
                null_mut(),
                0,
                &mut required,
                null_mut(),
            );
        }
        if required < 8 || required > 64 * 1024 {
            return Err(Error::Platform(
                "invalid adapter interface detail size".into(),
            ));
        }
        // u64 allocation preserves alignment for both Win32/Win64 structures.
        let mut storage = vec![0u64; (required as usize).div_ceil(8)];
        let detail = storage
            .as_mut_ptr()
            .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        unsafe {
            (*detail).cbSize = if cfg!(target_pointer_width = "64") {
                8
            } else {
                6
            };
        }
        let mut device: SP_DEVINFO_DATA = unsafe { zeroed() };
        device.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                self.0,
                &interface,
                detail,
                required,
                null_mut(),
                &mut device,
            )
        } == 0
        {
            return Err(error("SetupDiGetDeviceInterfaceDetailW", unsafe {
                GetLastError()
            }));
        }
        self.instance(&device)
    }
}
impl Drop for DeviceSet {
    fn drop(&mut self) {
        unsafe {
            SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

#[derive(Clone)]
struct Topology {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}
const FORCED_OUTPUT: u32 = DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_BOOT
    | DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_PATH
    | DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM;

fn monitorless_forced_output(status: u32, monitor_path: &[u16]) -> bool {
    status & FORCED_OUTPUT != 0 && monitor_path.first().copied().unwrap_or(0) == 0
}

fn query(flags: u32) -> Result<Topology> {
    for _ in 0..4 {
        let (mut paths_count, mut modes_count) = (0, 0);
        let query_flags = flags | QDC_VIRTUAL_MODE_AWARE;
        let code =
            unsafe { GetDisplayConfigBufferSizes(query_flags, &mut paths_count, &mut modes_count) };
        if code != 0 {
            return Err(error("GetDisplayConfigBufferSizes", code));
        }
        if paths_count > 4096 || modes_count > 8192 {
            return Err(Error::Platform(
                "display topology exceeds safety bound".into(),
            ));
        }
        let mut paths = vec![unsafe { zeroed() }; paths_count as usize];
        let mut modes = vec![unsafe { zeroed() }; modes_count as usize];
        let mut database_topology = 0;
        let topology_id = if flags == QDC_DATABASE_CURRENT {
            &mut database_topology as *mut i32
        } else {
            null_mut()
        };
        let code = unsafe {
            QueryDisplayConfig(
                query_flags,
                &mut paths_count,
                paths.as_mut_ptr(),
                &mut modes_count,
                modes.as_mut_ptr(),
                topology_id,
            )
        };
        if code == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if code != 0 {
            return Err(error("QueryDisplayConfig", code));
        }
        paths.truncate(paths_count as usize);
        modes.truncate(modes_count as usize);
        // A headless console can retain a forced output with cached EDID but
        // no monitor interface. It is not a device to preserve or restore:
        // Windows replaces it when the first real monitor is connected.
        // Keep exact identity checks for every output backed by a monitor.
        let mut monitors = Vec::with_capacity(paths.len());
        for path in paths {
            if path.targetInfo.statusFlags & FORCED_OUTPUT != 0
                && monitorless_forced_output(path.targetInfo.statusFlags, &target_name(&path)?.monitorDevicePath)
            {
                continue;
            }
            monitors.push(path);
        }
        return Ok(Topology { paths: monitors, modes });
    }
    Err(Error::Platform(
        "display topology changed repeatedly while enumerating".into(),
    ))
}

// Windows virtual clones keep one real source per adapter. Legacy CCD queries
// can expose synthetic routes instead, hiding the exact new IDD target.
fn source_mode_index(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    let packed = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
    if path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 { packed >> 16 } else { packed }
}
fn target_mode_index(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    let packed = unsafe { path.targetInfo.Anonymous.modeInfoIdx };
    if path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 { packed >> 16 } else { packed }
}
fn set_source_mode_index(path: &mut DISPLAYCONFIG_PATH_INFO, index: usize) -> Result<()> {
    let index = u32::try_from(index).map_err(|_| Error::Platform("too many display modes".into()))?;
    path.sourceInfo.Anonymous.modeInfoIdx = if path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 {
        if index >= 0xffff {return Err(Error::Platform("too many virtual display modes".into()));}
        (index << 16) | 0xffff // no clone group; this path has its own source mode
    } else { index };
    Ok(())
}

fn target_name(path: &DISPLAYCONFIG_PATH_INFO) -> Result<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut name: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { zeroed() };
    name.header = header::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(
        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        path.targetInfo.adapterId,
        path.targetInfo.id,
    );
    get_info(&mut name)?;
    Ok(name)
}

fn active_monitor(interface: &str) -> Result<DISPLAYCONFIG_PATH_INFO> {
    let mut found = None;
    for path in query(QDC_ONLY_ACTIVE_PATHS)?.paths {
        if path.targetInfo.targetAvailable == 0 { continue; }
        let name = target_name(&path)?;
        if text(&name.monitorDevicePath).eq_ignore_ascii_case(interface) {
            if found.replace(path).is_some() {
                return Err(Error::Platform(uu_i18n::text("无法唯一识别当前远端显示器").into()));
            }
        }
    }
    found.ok_or_else(|| Error::Platform(uu_i18n::text("当前远端显示器已不可用").into()))
}

pub(crate) fn display_hdr(
    capture: impl FnOnce() -> Result<(String, bool)> + Send + 'static,
    operation: crate::native_displays::hdr::Operation,
) -> Result<crate::native_displays::hdr::Color> {
    worker(move || {
        let (interface, writable) = capture()?;
        let path = active_monitor(&interface)?;
        let mut color = color_api::read(&path)?;
        if let Some(enabled) = operation.target(color.hdr_user_enabled) {
            if !writable {
                return Err(Error::Platform(uu_i18n::text("当前会话无权更改远端 HDR").into()));
            }
            if enabled != color.hdr_user_enabled {
                color_api::set(&path, enabled)?;
                // The graphics driver can temporarily republish the target while
                // applying output color. Confirm against the same monitor path.
                let deadline = std::time::Instant::now() + Duration::from_millis(750);
                loop {
                    if let Ok(current) = active_monitor(&interface).and_then(|path| color_api::read(&path)) {
                        color = current;
                        if color.hdr_user_enabled == enabled && color.hdr_active == enabled { break; }
                    }
                    if std::time::Instant::now() >= deadline { break; }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if color.hdr_user_enabled != enabled {
                    return Err(Error::Platform(uu_i18n::text("远端 HDR 状态尚未确认").into()));
                }
            }
        }
        Ok(crate::native_displays::hdr::Color {
            supported: color.hdr_supported,
            enabled: color.hdr_user_enabled,
            active: color.hdr_active,
            writable,
        })
    })?
}

fn target_key(path: &DISPLAYCONFIG_PATH_INFO) -> Result<(TargetKey, String)> {
    let name = target_name(path)?;
    let monitor_path = text(&name.monitorDevicePath).to_ascii_lowercase();
    if monitor_path.is_empty() {
        return Err(Error::Platform("monitor identity is unavailable".into()));
    }
    Ok((
        TargetKey {
            adapter: adapter(path.targetInfo.adapterId),
            target: path.targetInfo.id,
            monitor_path,
        },
        text(&name.monitorFriendlyDeviceName),
    ))
}
fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> Result<String> {
    let mut name: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { zeroed() };
    name.header = header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        path.sourceInfo.adapterId,
        path.sourceInfo.id,
    );
    get_info(&mut name)?;
    Ok(text(&name.viewGdiDeviceName))
}
fn color(path: &DISPLAYCONFIG_PATH_INFO) -> Result<(bool, bool)> {
    let state = color_api::read(path)?;
    Ok((state.hdr_supported, state.hdr_active))
}
fn set_color(path: &DISPLAYCONFIG_PATH_INFO, hdr: bool) -> Result<()> {
    color_api::set(path, hdr)
}

struct Scene {
    active: Topology,
    all: Topology,
    instances: HashSet<String>,
    supported_adapters: BTreeMap<(u32, i32), String>,
}
fn adapter_instance(devices: &DeviceSet, luid: LUID) -> Result<String> {
    let mut name: DISPLAYCONFIG_ADAPTER_NAME = unsafe { zeroed() };
    name.header = header::<DISPLAYCONFIG_ADAPTER_NAME>(DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, luid, 0);
    get_info(&mut name)?;
    devices.interface_instance(&name.adapterDevicePath)
}

pub(super) fn check_reinstall_captures(captures: &[(String, Option<String>)], mtt_instances: &[String]) -> Result<()> {
    if mtt_instances.is_empty() || captures.is_empty() {
        return Ok(());
    }
    let unknown = |client: &str| Error::Platform(uu_i18n::format!("暂时无法确认 {client} 正在串流哪块显示器。请等待连接或切屏完成后再重试。"));
    let active = query(QDC_ONLY_ACTIVE_PATHS).map_err(|_| unknown(&captures[0].0))?;
    let devices = DeviceSet::displays().map_err(|_| unknown(&captures[0].0))?;
    let identities: Vec<_> = active.paths.iter().map(|path| target_key(path).ok().map(|(key, _)| key)).collect();
    let source = |path: &DISPLAYCONFIG_PATH_INFO| (adapter(path.sourceInfo.adapterId), path.sourceInfo.id);
    let origin = |path: &DISPLAYCONFIG_PATH_INFO| {
        let mode = active.modes.get(source_mode_index(path) as usize)?;
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE || (adapter(mode.adapterId), mode.id) != source(path) {
            return None;
        }
        let position = unsafe { mode.Anonymous.sourceMode.position };
        Some((position.x, position.y))
    };
    for (client, monitor) in captures {
        let monitor = monitor.as_deref().ok_or_else(|| unknown(client))?;
        let mut matches = active.paths.iter().zip(&identities).filter(|(_, identity)| {
            identity.as_ref().is_some_and(|key| key.monitor_path.eq_ignore_ascii_case(monitor))
        });
        let (captured, _) = matches.next().ok_or_else(|| unknown(client))?;
        if matches.next().is_some() { return Err(unknown(client)); }
        let captured_origin = origin(captured);
        for path in &active.paths {
            // Clones can share a CCD source or, across adapters, a desktop origin.
            let same_source = source(path) == source(captured);
            let origins = captured_origin.zip(origin(path));
            if !same_source && origins.is_some_and(|(a, b)| a != b) { continue; }
            let instance = adapter_instance(&devices, path.targetInfo.adapterId).map_err(|_| unknown(client))?;
            if mtt_instances.iter().any(|mtt| mtt.eq_ignore_ascii_case(&instance)) {
                if !same_source && origins.is_none() { return Err(unknown(client)); }
                return Err(Error::Platform(uu_i18n::format!("{client} 正在串流要移除的虚拟显示器或它的复制屏。请先切换到其它显示器或断开该会话。")));
            }
        }
    }
    Ok(())
}
fn scene() -> Result<Scene> {
    let devices = DeviceSet::displays()?;
    let instances = devices.supported_instances()?;
    let all = query(QDC_ALL_PATHS)?;
    let active = query(QDC_ONLY_ACTIVE_PATHS)?;
    let mut supported_adapters = BTreeMap::new();
    let mut seen = BTreeSet::new();
    // An adapter can finish publishing between the two CCD queries. Resolve
    // exact PnP ownership for the freshest active set too; absence from the
    // earlier all-path sample must not turn our own adapter into a foreign one.
    for path in all.paths.iter().chain(active.paths.iter()) {
        let id = adapter(path.targetInfo.adapterId);
        if !seen.insert(id) {
            continue;
        }
        if let Ok(instance) = adapter_instance(&devices, path.targetInfo.adapterId) {
            if instances.contains(&instance) {
                supported_adapters.insert(id, instance);
            }
        }
    }
    Ok(Scene {
        active,
        all,
        instances,
        supported_adapters,
    })
}
fn refresh_millihz(rate: DISPLAYCONFIG_RATIONAL) -> Option<u32> {
    config_apply::refresh_millihz(rate.Numerator, rate.Denominator)
}
fn actual(
    path: &DISPLAYCONFIG_PATH_INFO,
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Result<Option<Spec>> {
    if path.flags & DISPLAYCONFIG_PATH_ACTIVE == 0 {
        return Ok(None);
    }
    let index = source_mode_index(path);
    let mode = modes
        .get(index as usize)
        .filter(|mode| mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        .ok_or_else(|| Error::Platform("active source has no validated source mode".into()))?;
    let source = unsafe { mode.Anonymous.sourceMode };
    let refresh_millihz = refresh_millihz(path.targetInfo.refreshRate)
        .ok_or_else(|| Error::Platform("active target has no valid refresh rate".into()))?;
    Ok(Some(Spec {
        width: source.width,
        height: source.height,
        refresh_millihz,
        hdr: color(path)?.1,
    }))
}
fn inventory(scene: &Scene) -> Result<Inventory> {
    let used: BTreeSet<_> = scene
        .active
        .paths
        .iter()
        .map(|path| (adapter(path.sourceInfo.adapterId), path.sourceInfo.id))
        .collect();
    let mut targets = BTreeMap::<TargetKey, Target>::new();
    for path in &scene.all.paths {
        if !scene
            .supported_adapters
            .contains_key(&adapter(path.targetInfo.adapterId))
            || path.targetInfo.targetAvailable == 0
        {
            continue;
        }
        let Ok((key, name)) = target_key(path) else {
            continue;
        };
        let active_path = scene.active.paths.iter().find(|p| {
            adapter(p.targetInfo.adapterId) == key.adapter && p.targetInfo.id == key.target
        });
        let active = active_path.is_some();
        let selected = active_path.unwrap_or(path);
        let available =
            !active && !used.contains(&(adapter(path.sourceInfo.adapterId), path.sourceInfo.id));
        let entry = targets.entry(key.clone()).or_insert(Target {
            key,
            name,
            source: source_name(selected).unwrap_or_default(),
            active,
            available: false,
            actual: if active {
                actual(selected, &scene.active.modes)?
            } else {
                None
            },
        });
        entry.available |= available;
    }
    Ok(Inventory {
        supported: true,
        driver_present: !scene.instances.is_empty(),
        targets: targets.into_values().collect(),
        explanation: None,
    })
}

// Compare semantic modes and target identities, not transient mode-array indices
// or driver status flags. A fresh OS layout is never replaced with an old global
// snapshot during cleanup: only our exact target is removed from the fresh set.
pub(super) type Fingerprints = BTreeMap<TargetKey, Vec<i64>>;

fn fingerprint_change(before: &Fingerprints, after: &Fingerprints, key: &TargetKey) -> String {
    let Some(current) = after.get(key) else {
        return "original full monitor identity is temporarily unavailable or has been replaced".into();
    };
    let Some(previous) = before.get(key) else { return "output was absent before preparation".into(); };
    let fields = ["width", "height", "pixel format", "x", "y", "source ID", "rotation", "scaling",
        "refresh numerator", "refresh denominator", "HDR active", "color API", "color flags",
        "active color mode", "color encoding", "bits per channel"];
    fields.iter().zip(previous.iter().zip(current)).filter_map(|(name, (old, new))| {
        (old != new).then(|| format!("{name}: {old} -> {new}"))
    }).collect::<Vec<_>>().join(", ")
}

// QueryDisplayConfig and monitor interfaces are asynchronous during PnP. Wait
// only by reading; writes remain outside this helper and still use fresh exact
// identity and unchanged-original checks at their submission boundary.
pub(super) fn settled_readback<T: Clone + Eq>(
    timeout: Duration,
    checkpoint: &(dyn Fn() -> super::preparation::Result<()> + Sync),
    mut read: impl FnMut() -> Result<T>,
) -> Result<T> {
    let start = std::time::Instant::now();
    let mut settling = super::capacity_policy::Settling::default();
    loop {
        checkpoint().map_err(|e| Error::Platform(e.message))?;
        let last = match read() {
            Ok(value) => {
                if settling.observe(start.elapsed(), Some(&value)) { return Ok(value); }
                "complete display observations are still changing".to_owned()
            }
            Err(error) => {
                settling.observe(start.elapsed(), None);
                error.to_string()
            }
        };
        if start.elapsed() >= timeout {
            return Err(Error::Platform(format!("display state did not settle within {} seconds: {last}", timeout.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub(super) fn active_signature() -> Result<Fingerprints> {
    fingerprints(&query(QDC_ONLY_ACTIVE_PATHS)?, None)
}
pub(super) fn targets_for_instance(instance: &str) -> Result<Vec<Target>> {
    let scene = scene()?;
    Ok(inventory(&scene)?
        .targets
        .into_iter()
        .filter(|target| {
            scene
                .supported_adapters
                .get(&target.key.adapter)
                .is_some_and(|value| value == instance)
        })
        .collect())
}
fn fingerprints(topology: &Topology, exclude: Option<&TargetKey>) -> Result<Fingerprints> {
    fingerprints_with_color(topology, exclude, false)
}
fn mode_fingerprints(topology: &Topology, exclude: Option<&TargetKey>) -> Result<Fingerprints> {
    fingerprints_with_color(topology, exclude, true)
}
fn fingerprints_with_color(topology: &Topology, exclude: Option<&TargetKey>, mode_change:bool) -> Result<Fingerprints> {
    let mut result = BTreeMap::new();
    for path in &topology.paths {
        let (key, _) = target_key(path)?;
        if exclude == Some(&key) {
            continue;
        }
        let index = source_mode_index(path);
        let mode = topology
            .modes
            .get(index as usize)
            .filter(|mode| mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .ok_or_else(|| Error::Platform("cannot preserve an active source mode".into()))?;
        let source = unsafe { mode.Anonymous.sourceMode };
        let color = color_api::read(path)?;
        let mut fingerprint = vec![
            i64::from(source.width),
            i64::from(source.height),
            i64::from(source.pixelFormat),
            i64::from(source.position.x),
            i64::from(source.position.y),
            i64::from(path.sourceInfo.id),
            i64::from(path.targetInfo.rotation),
            i64::from(path.targetInfo.scaling),
            i64::from(path.targetInfo.refreshRate.Numerator),
            i64::from(path.targetInfo.refreshRate.Denominator),
            i64::from(color.hdr_active),
        ];
        // WCG changes must remain visible to the original-output guard even
        // though actual.hdr now correctly classifies WCG as SDR.
        fingerprint.extend(if mode_change {color.mode_signature()} else {color.signature()});
        result.insert(key, fingerprint);
    }
    Ok(result)
}
fn submit_config(topology: &Topology, flag: u32) -> u32 {
    unsafe { SetDisplayConfig(topology.paths.len() as u32, topology.paths.as_ptr(),
        topology.modes.len() as u32, topology.modes.as_ptr(),
        SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE | flag) as u32 }
}
fn apply(topology: &Topology, apply_submitted: &mut bool) -> Result<()> {
    use super::config_apply::{self, Phase};
    config_apply::run(apply_submitted, |phase| {
        let (flag, operation) = match phase {
            Phase::Validate => (SDC_VALIDATE, "SetDisplayConfig(VALIDATE)"),
            Phase::Apply => (SDC_APPLY, "SetDisplayConfig(APPLY)"),
        };
        let code = submit_config(topology, flag);
        if phase == Phase::Validate && code == windows_sys::Win32::Foundation::ERROR_BAD_CONFIGURATION {
            return Err(Error::InvalidDisplayConfiguration);
        }
        if code != 0 { return Err(error(operation, code)); }
        Ok(())
    })
}

/// Supply an independent source for an explicitly owned target. Existing
/// outputs retain their paths/modes, including the source of a cloned sibling.
fn plan_owned_mode(active:Topology,all:&Topology,selected:Option<usize>,key:&TargetKey,spec:Spec,extend_right:bool)->Result<Topology> {
    plan_owned_mode_at(active,all,selected,key,spec,extend_right,None)
}
fn plan_owned_mode_at(mut active: Topology, all: &Topology, selected: Option<usize>, key: &TargetKey, spec: Spec, extend_right: bool, remembered:Option<Position>) -> Result<Topology> {
    let identity = |path:&DISPLAYCONFIG_PATH_INFO| (adapter(path.sourceInfo.adapterId),path.sourceInfo.id);
    let used:BTreeSet<_> = active.paths.iter().enumerate().filter(|(i,_)|Some(*i)!=selected).map(|(_,path)|identity(path)).collect();
    let current = selected.map(|i|active.paths[i]);
    let cloned = current.is_some_and(|path| {
        if used.contains(&identity(&path)) {return true;}
        let Some(mode)=active.modes.get(source_mode_index(&path) as usize) else{return false;};
        let position=unsafe{mode.Anonymous.sourceMode.position};
        active.paths.iter().enumerate().filter(|(i,_)|Some(*i)!=selected).any(|(_,p)| {
            active.modes.get(source_mode_index(p) as usize).is_some_and(|m| {
                let other=unsafe{m.Anonymous.sourceMode.position};other.x==position.x&&other.y==position.y
            })
        })
    });
    let mut path = if let Some(path)=current.filter(|p|!used.contains(&identity(p))) {path} else {
        all.paths.iter().find(|p|p.targetInfo.targetAvailable!=0 && !used.contains(&identity(p)) && target_key(p).is_ok_and(|(candidate,_)|&candidate==key)).copied().ok_or(Error::NoAvailableSlot)?
    };
    let mut rectangles=Vec::new();
    for (_,other) in active.paths.iter().enumerate().filter(|(i,_)|Some(*i)!=selected) {
        let mode=active.modes.get(source_mode_index(other) as usize).ok_or(Error::UnknownSlot)?;
        if mode.infoType!=DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {return Err(Error::UnknownSlot);}
        let source=unsafe{mode.Anonymous.sourceMode};
        rectangles.push((Position{x:source.position.x,y:source.position.y},source.width,source.height));
    }
    let previous=if !extend_right&&!cloned {current.and_then(|p|active.modes.get(source_mode_index(&p) as usize)).map(|m|{let p=unsafe{m.Anonymous.sourceMode.position};Position{x:p.x,y:p.y}})}else{None};
    let position=super::placement::choose(spec,remembered.or(previous),&rectangles)?;
    let position=POINTL{x:position.x,y:position.y};
    // Reusing an independent live path keeps its exact target signal,
    // desktop-image record and driver scaling. Only a source move is needed
    // when its requested size and rate already match.
    if let Some(current) = current.filter(|p| !cloned && refresh_millihz(p.targetInfo.refreshRate) == Some(spec.refresh_millihz)) {
        if let Some(mode) = active.modes.get_mut(source_mode_index(&current) as usize) {
            if mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && mode.id == current.sourceInfo.id
                && adapter(mode.adapterId) == adapter(current.sourceInfo.adapterId)
            {
                let source = unsafe { &mut mode.Anonymous.sourceMode };
                if source.width == spec.width && source.height == spec.height {
                    source.position = position;
                    return Ok(active);
                }
            }
        }
    }
    let mut source:DISPLAYCONFIG_MODE_INFO=unsafe{zeroed()};
    source.infoType=DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;source.adapterId=path.sourceInfo.adapterId;source.id=path.sourceInfo.id;
    source.Anonymous.sourceMode=DISPLAYCONFIG_SOURCE_MODE{width:spec.width,height:spec.height,pixelFormat:DISPLAYCONFIG_PIXELFORMAT_32BPP,position};
    // Reuse this source's entry when it is not shared. CCD requires one entry
    // per source identity even when an old mode becomes unused by this path.
    let index=active.modes.iter().position(|m|m.infoType==DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE && adapter(m.adapterId)==identity(&path).0 && m.id==path.sourceInfo.id);
    let index=match index {Some(i)=>{active.modes[i]=source;i},None=>{let i=active.modes.len();active.modes.push(source);i}};
    set_source_mode_index(&mut path,index)?;
    path.targetInfo.Anonymous.modeInfoIdx=DISPLAYCONFIG_PATH_MODE_IDX_INVALID; // recalculate target and desktop-image modes
    path.targetInfo.refreshRate=DISPLAYCONFIG_RATIONAL{Numerator:spec.refresh_millihz,Denominator:1000};
    path.targetInfo.scanLineOrdering=DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    if let Some(i)=selected {active.paths[i]=path;} else {active.paths.push(path);}
    Ok(active)
}

struct DisplaySnapshot {
    scene: Scene,
    fingerprints: Fingerprints,
    active_keys: Vec<TargetKey>,
    available: BTreeSet<TargetKey>,
}
fn available_keys(topology: &Topology) -> BTreeSet<TargetKey> {
    topology.paths.iter().filter(|p| p.targetInfo.targetAvailable != 0)
        .filter_map(|p| target_key(p).ok().map(|v| v.0)).collect()
}
fn snapshot()->Result<DisplaySnapshot> {
    let scene=scene()?;
    let fingerprints=mode_fingerprints(&scene.active,None)?;
    let active_keys = scene.active.paths.iter().map(|p| target_key(p).map(|(key, _)| key)).collect::<Result<Vec<_>>>()?;
    if active_keys.iter().any(|key| !fingerprints.contains_key(key)) { return Err(Error::TargetPending); }
    let available = available_keys(&scene.all);
    Ok(DisplaySnapshot{scene,fingerprints,active_keys,available})
}
/// CCD mode indices refer to this call's array. Discard orphaned modes from
/// removed adapters and rebind all three virtual-mode indices, retaining
/// foreign clone groups and exact timing records.
fn compact_topology(mut topology:Topology)->Result<Topology> {
    let mut required=BTreeSet::new();
    for path in &topology.paths {
        let virtual_mode=path.flags&DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE!=0;
        let invalid=if virtual_mode {0xffff}else{u32::MAX};
        for index in [source_mode_index(path),target_mode_index(path)] {if index!=invalid {required.insert(index);}}
        if virtual_mode {let desktop=unsafe{path.targetInfo.Anonymous.modeInfoIdx}&0xffff;if desktop!=0xffff {required.insert(desktop);}}
    }
    let mut modes=Vec::new();let mut indices=BTreeMap::new();
    for index in required {
        let value=topology.modes.get(index as usize).ok_or(Error::UnknownSlot)?;
        indices.insert(index,modes.len() as u32);modes.push(*value);
    }
    let map=|index:u32,invalid:u32|->Result<u32> {if index==invalid {Ok(invalid)}else{indices.get(&index).copied().ok_or(Error::UnknownSlot)}};
    for path in &mut topology.paths {
        let source=unsafe{path.sourceInfo.Anonymous.modeInfoIdx};let target=unsafe{path.targetInfo.Anonymous.modeInfoIdx};
        if path.flags&DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE!=0 {
            path.sourceInfo.Anonymous.modeInfoIdx=(map(source>>16,0xffff)?<<16)|(source&0xffff);
            path.targetInfo.Anonymous.modeInfoIdx=(map(target>>16,0xffff)?<<16)|map(target&0xffff,0xffff)?;
        }else {
            path.sourceInfo.Anonymous.modeInfoIdx=map(source,u32::MAX)?;
            path.targetInfo.Anonymous.modeInfoIdx=map(target,u32::MAX)?;
        }
    }
    topology.modes=modes;Ok(topology)
}
fn position_of(topology:&Topology,key:&TargetKey)->Result<Option<Position>> {
    let Some(path)=topology.paths.iter().find(|p|target_key(p).is_ok_and(|(k,_)|&k==key)) else {return Ok(None);};
    let source=topology.modes.get(source_mode_index(path) as usize).ok_or(Error::UnknownSlot)?;
    let p=unsafe{source.Anonymous.sourceMode.position};Ok(Some(Position{x:p.x,y:p.y}))
}
fn owned_placements(before:&Topology,existing:&[(TargetKey,Spec)])->Result<Vec<(TargetKey,Spec,Option<Position>)>> {
    let mut placements = Vec::new();
    for (key, spec) in existing {
        // Preserve siblings that were active before the mutation. Cached leases
        // of other removed or disconnected devices are not activation requests.
        let Some(path) = before.paths.iter().find(|p| target_key(p).is_ok_and(|(k, _)| k == *key)) else { continue };
        placements.push((key.clone(), actual(path, &before.modes)?.unwrap_or(*spec), position_of(before, key)?));
    }
    Ok(placements)
}
fn mode_matches(requested: Spec, observed: Spec) -> bool {
    requested.width == observed.width && requested.height == observed.height
        && requested.refresh_millihz.abs_diff(observed.refresh_millihz) <= 1
        && requested.hdr == observed.hdr
}
// VALIDATE rejected the exact new mode. An alternate is offered only if the
// same complete desktop validates with no other difference and no APPLY.
fn rejected_new_mode(mut proposal: Topology, index: usize, spec: Spec) -> Error {
    if let Some(alternative) = RefreshAlternative::nearest_integer(spec) {
        let path = &mut proposal.paths[index];
        path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: alternative.available.refresh_millihz, Denominator: 1000,
        };
        if (!spec.hdr || color(path).is_ok_and(|(supported, _)| supported))
            && submit_config(&proposal, SDC_VALIDATE) == 0
        {
            return Error::AlternativeRefresh(alternative);
        }
    }
    let width = spec.width;
    let height = spec.height;
    let hz = format!("{:.3}", spec.refresh_millihz as f64 / 1000.0);
    Error::Platform(uu_i18n::format!("Windows 无法验证新虚拟屏的 {width}×{height}、{hz} Hz 显示模式（错误 1610）。"))
}
fn configure_owned_set(scope:&str,desired:&[(TargetKey,Spec,Option<Position>)],before:&DisplaySnapshot,retiring:Option<&TargetKey>)->Result<()> {
    if desired.is_empty()&&retiring.is_none() {return Ok(());}
    let mut owned:BTreeSet<_>=desired.iter().map(|(k,_,_)|k.clone()).collect();
    if let Some(key)=retiring {owned.insert(key.clone());}
    // Every desired path must still be backed by our exact same-scope ledger.
    let mut authorized=demand::owned_keys(scope)?;
    let fresh=scene()?;
    if let Some(key) = retiring {
        // Only the caller that just completed exact removal can retire this
        // key. If Windows has already recycled it, leave the new device alone.
        if fresh.supported_adapters.contains_key(&key.adapter) { return Err(Error::TargetPending); }
        authorized.insert(key.clone());
    }
    if !owned.is_subset(&authorized) {return Err(Error::WrongOwner);}
    let foreign=|topology:&Topology|->Result<_> {
        let paths=topology.paths.iter().filter_map(|p|target_key(p).ok().filter(|(k,_)|!owned.contains(k)).map(|_|*p)).collect();
        mode_fingerprints(&Topology{paths,modes:topology.modes.clone()},None)
    };
    let baseline = &before.scene.active;
    let preserved: Fingerprints = before.fingerprints.iter().filter(|(k,_)|!owned.contains(*k)).map(|(k,v)|(k.clone(),v.clone())).collect();
    // Compare external outputs across the hotplug. Use the old snapshot's
    // bound identities when removing a path whose monitor is already gone.
    let available = available_keys(&fresh.all);
    if before.available.difference(&owned).ne(available.difference(&owned)) {return Err(Error::Platform("external display identities changed during virtual display connection".into()));}
    let mut proposal = baseline.clone();
    let mut keys = before.active_keys.clone();
    if let Some(retiring) = retiring {
        if let Some(index) = keys.iter().position(|k| k == retiring) {
            keys.remove(index);
            proposal.paths.remove(index);
        }
    }
    for (key, spec, position) in desired {
        let mut selected = keys.iter().position(|k| k == key);
        if let Some(i) = selected {
            let previous = &proposal.paths[i];
            let same_route = fresh.all.paths.iter().any(|p| p.targetInfo.targetAvailable != 0
                && adapter(p.targetInfo.adapterId) == key.adapter && p.targetInfo.id == key.target
                && adapter(p.sourceInfo.adapterId) == adapter(previous.sourceInfo.adapterId)
                && p.sourceInfo.id == previous.sourceInfo.id);
            if !same_route {
                keys.remove(i);
                proposal.paths.remove(i);
                selected = None;
            }
        }
        proposal = plan_owned_mode_at(proposal, &fresh.all, selected, key, *spec, true, *position)?;
        if selected.is_none() { keys.push(key.clone()); }
    }
    // Windows recreates its own placeholder when the last monitor's PnP
    // device is removed. There is no real path left to submit to CCD.
    if proposal.paths.is_empty() && retiring.is_some() {
        if fresh.active.paths.is_empty() {
            return Ok(());
        }
        return Err(Error::Platform("desktop outputs changed after removing the last virtual display".into()));
    }
    let proposal=compact_topology(proposal)?;
    let mut submitted=false;
    if let Err(error) = apply(&proposal, &mut submitted) {
        if matches!(error, Error::InvalidDisplayConfiguration) && retiring.is_none() {
            // Only test a change to the newly allocated target in the failed
            // proposal. All other source and target timings remain identical.
            let mut added = desired.iter().filter(|(key, _, _)| !before.active_keys.contains(key));
            if let (Some((key, spec, _)), None) = (added.next(), added.next()) {
                let index = keys.iter().position(|k| k == key).ok_or(Error::UnknownSlot)?;
                return Err(rejected_new_mode(proposal, index, *spec));
            }
        }
        return Err(error);
    }
    // A successful CCD apply can initially publish the new target in its boot
    // mode. Wait for the exact targets before setting color once, then verify
    // their modes on a fresh read. Foreign topology changes fail immediately.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let read_owned = |verify_modes: bool| -> Result<Topology> {
        loop {
            let topology = query(QDC_ONLY_ACTIVE_PATHS)?;
            if foreign(&topology)? != preserved {
                return Err(Error::Platform("another display changed during owned display connection".into()));
            }
            let mut mismatch = None;
            for (key, requested, _) in desired {
                let path = topology.paths.iter().find(|p| target_key(p).is_ok_and(|(k, _)| &k == key));
                if !verify_modes && path.is_some() { continue; }
                let observed = match path {
                    Some(path) => actual(path, &topology.modes),
                    None => Ok(None),
                };
                if !matches!(&observed, Ok(Some(mode)) if mode_matches(*requested, *mode)) {
                    mismatch = Some((key, requested, observed));
                    break;
                }
            }
            let Some((key, requested, observed)) = mismatch else { return Ok(topology); };
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                let observed = match observed {
                    Ok(Some(mode)) => format!("{mode:?}"),
                    Ok(None) => "target not active".into(),
                    Err(error) => error.to_string(),
                };
                return Err(Error::Platform(format!(
                    "virtual display mode did not settle for {}: requested {requested:?}, actual {observed}",
                    key.monitor_path
                )));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    };
    let active=read_owned(false)?;
    for (key,spec,_) in desired {
        let path=active.paths.iter().find(|p|target_key(p).is_ok_and(|(k,_)|&k==key)).ok_or(Error::UnknownSlot)?;
        set_color(path,spec.hdr)?;
    }
    read_owned(true)?;
    // Preference storage is not ownership or device removal. The application
    // retains its own per-definition position even if the Windows cache lags.
    if let Err(error)=provision::capacity::persist_owned_live(&authorized) {tracing::warn!(%error,"Windows connected-display preference was not saved");}
    Ok(())
}
fn configure_owned_mode(scope:&str,key:&TargetKey,spec:Spec,creation:bool)->std::result::Result<Target,ActivationFailure> {
    // A new PnP monitor may become active between enumeration and this call
    // when Windows applies its saved connected-display configuration. The
    // exact owned claim permits both states; observe it afresh under the lock.
    let observed = (|| -> Result<_> {
        let owned = demand::owned_keys(scope)?;
        if !owned.contains(key) { return Err(Error::DeviceOwnershipChanged); }
        let active = scene()?.active.paths.iter().any(|p| target_key(p).is_ok_and(|(candidate, _)| &candidate == key));
        Ok((owned, active))
    })();
    let (owned,active)=observed.map_err(|error|ActivationFailure{message:error.to_string(),activated:false})?;
    let target=configure_mode(key,spec,active,creation)?;
    if let Err(error) = provision::capacity::persist_owned_live(&owned) {
        tracing::warn!(%error, "Windows connected-display preference was not saved");
    }
    Ok(target)
}
fn configure_mode(key: &TargetKey, spec: Spec, existing:bool, extend_right:bool) -> std::result::Result<Target, ActivationFailure> {
    let mut apply_submitted = false;
    let result = (|| -> Result<Target> {
        let before = scene()?;
        let targets = inventory(&before)?;
        if !targets
            .targets
            .iter()
            .any(|target| &target.key == key && (extend_right || if existing {target.active}else{target.available && !target.active}))
        {
            return Err(Error::NoAvailableSlot);
        }
        let preserved = mode_fingerprints(&before.active, if existing {Some(key)}else{None})?;
        let selected = before.active.paths.iter().position(|path| target_key(path).is_ok_and(|(candidate,_)| &candidate == key));
        let proposal = plan_owned_mode(before.active, &before.all, selected, key, spec, extend_right)?;
        // Do not use SDC_ALLOW_CHANGES: it could silently change another screen
        // to make an unsupported mode work. Unsupported requests fail instead.
        apply(&proposal, &mut apply_submitted)?;
        for _ in 0..20 {
            let after = scene()?;
            let observed = mode_fingerprints(&after.active, Some(key))?;
            if observed != preserved {
                let changes=preserved.keys().filter(|key|observed.get(*key)!=preserved.get(*key)).map(|key|format!("{}: {}",key.monitor_path,fingerprint_change(&preserved,&observed,key))).collect::<Vec<_>>().join("; ");
                return Err(Error::Platform(format!("another display changed during activation; refusing to claim success: {changes}")));
            }
            if let Some(path) = after
                .active
                .paths
                .iter()
                .find(|path| target_key(path).is_ok_and(|(candidate, _)| &candidate == key))
            {
                set_color(path, spec.hdr)?;
                // HDR is a separate Windows operation. Verify the other paths
                // again afterwards rather than reusing the pre-HDR snapshot.
                let committed = query(QDC_ONLY_ACTIVE_PATHS)?;
                if mode_fingerprints(&committed, Some(key))? != preserved {
                    return Err(Error::Platform(
                        "another display changed during HDR configuration".into(),
                    ));
                }
                let Some(path) = committed
                    .paths
                    .iter()
                    .find(|path| target_key(path).is_ok_and(|(candidate, _)| &candidate == key))
                else {
                    return Err(Error::Platform(
                        "virtual display disappeared during HDR configuration".into(),
                    ));
                };
                let readback = actual(path, &committed.modes)?;
                if readback.is_some_and(|actual| mode_matches(spec, actual)) {
                    let source = source_name(path)?;
                    if !source.is_empty() {
                        return Ok(Target {
                            key: key.clone(),
                            name: target_key(path)?.1,
                            source,
                            active: true,
                            available: false,
                            actual: readback,
                        });
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err(Error::Platform(
            "virtual display mode/HDR/source readback did not match the request".into(),
        ))
    })();
    result.map_err(|error| ActivationFailure {
        message: format!(
            "requested virtual display {}x{} at {}.{:03} Hz ({}): {error}",
            spec.width,
            spec.height,
            spec.refresh_millihz / 1000,
            spec.refresh_millihz % 1000,
            if spec.hdr { "HDR" } else { "SDR" },
        ),
        activated: apply_submitted,
    })
}

pub(super) fn deactivate(key: &TargetKey, movable: &BTreeSet<TargetKey>) -> Result<()> {
    deactivate_keys(&BTreeSet::from([key.clone()]), false, true, movable)
}
fn deactivate_checked(key: &TargetKey, require_other_active: bool) -> Result<()> {
    deactivate_keys(&BTreeSet::from([key.clone()]), require_other_active, false, &BTreeSet::new())
}

/// Pool setup owns every target in this batch, including its inactive siblings.
/// Submit one topology without the entire batch, so no temporary sibling layout
/// can be normalized by Windows between individual removals.
pub(super) fn deactivate_claimed(
    targets: &[Target],
    claims: &BTreeMap<TargetKey, Box<dyn Claim>>,
) -> Result<()> {
    let keys:BTreeSet<_>=targets.iter().map(|target|target.key.clone()).collect();
    if keys.iter().any(|key|!claims.contains_key(key)) {return Err(Error::Claimed);}
    deactivate_keys(&keys, true, false, &BTreeSet::new())
}

fn deactivate_keys(keys: &BTreeSet<TargetKey>, require_other_active: bool, mode_change:bool, movable:&BTreeSet<TargetKey>) -> Result<()> {
    let mut before = scene()?;
    // A numeric ID can be recycled after a driver restart. Never fall back from
    // the full monitor path to a number, a name, or a different driver instance.
    let retained = super::config_apply::retained_indices(
        before
            .active
            .paths
            .iter()
            .map(|path| target_key(path).map(|(candidate, _)| candidate)),
        keys,
    )?;
    if retained.len() == before.active.paths.len() {
        return Ok(());
    }
    if require_other_active && retained.is_empty() {
        return Err(Error::LastActiveOutput);
    }
    let fingerprint:fn(&Topology,Option<&TargetKey>)->Result<Fingerprints>=if mode_change {mode_fingerprints} else {fingerprints};
    let preserved = super::capacity_policy::foreign(&fingerprint(&before.active, None)?, keys);
    before.active.paths = retained.iter().map(|index|before.active.paths[*index]).collect();
    let mut apply_submitted = false;
    apply(&before.active, &mut apply_submitted)?;
    let mut readback = || {
        let after = query(QDC_ONLY_ACTIVE_PATHS)?;
        // Reading every identity is required to prove absence. A retiring
        // monitor with no interface yet must wait, never masquerade as removed.
        if super::config_apply::retained_indices(after.paths.iter().map(|path| target_key(path).map(|(candidate,_)|candidate)), keys)?.len() != after.paths.len() {
            return Err(Error::Platform("virtual target remained active after removal".into()));
        }
        let mut observed=fingerprint(&after, None)?;
        // Windows may close the gap between our surviving siblings. Their
        // modes, color intent and full identities still have to be unchanged;
        // unrelated outputs never receive this positional allowance.
        for key in movable {
            if let (Some(expected),Some(actual))=(preserved.get(key),observed.get_mut(key)) {
                actual[3]=expected[3];actual[4]=expected[4];
            }
        }
        if observed != preserved {
            let changes=preserved.keys().filter(|key|observed.get(*key)!=preserved.get(*key))
                .map(|key|format!("{}: {}",key.monitor_path,fingerprint_change(&preserved,&observed,key))).collect::<Vec<_>>().join("; ");
            return Err(Error::Platform(format!("another display changed during removal; original layout was not replayed: {changes}")));
        }
        Ok(())
    };
    if readback().is_err() {
        settled_readback(Duration::from_secs(5), &|| Ok(()), &mut readback)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_one_display_leaves_other_missing_claims_disconnected() {
        let missing = TargetKey { adapter: (1, 0), target: 3, monitor_path: "removed".into() };
        let active = Topology { paths: Vec::new(), modes: Vec::new() };
        assert!(owned_placements(&active, &[(missing, Spec::default())]).unwrap().is_empty());
    }
    #[test]
    fn headless_forced_routes_do_not_turn_cached_edid_into_a_connected_monitor() {
        // R reports IN_USE | FORCED_AVAILABILITY_SYSTEM and cached 27E1 EDID,
        // but no monitor interface. BOOT/PATH forced outputs have the same
        // lifecycle; the mere FORCIBLE capability does not establish it.
        for forced in [DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_BOOT,
                       DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_PATH,
                       DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_SYSTEM] {
            assert!(monitorless_forced_output(1 | forced, &[0; 128]));
            assert!(!monitorless_forced_output(1 | forced, &[b'\\' as u16, 0]));
        }
        assert!(!monitorless_forced_output(1, &[0; 128]));
        assert!(!monitorless_forced_output(1 | 2, &[0; 128]));
    }
    #[test]
    fn compact_modes_drops_removed_adapters_and_preserves_foreign_virtual_clone_indices() {
        let mut modes=vec![unsafe{zeroed::<DISPLAYCONFIG_MODE_INFO>()};6];
        for (i,mode) in modes.iter_mut().enumerate() {mode.id=i as u32;}
        let mut virtual_path:DISPLAYCONFIG_PATH_INFO=unsafe{zeroed()};
        virtual_path.flags=DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
        virtual_path.sourceInfo.Anonymous.modeInfoIdx=(4<<16)|23;
        virtual_path.targetInfo.Anonymous.modeInfoIdx=(2<<16)|3;
        let mut legacy:DISPLAYCONFIG_PATH_INFO=unsafe{zeroed()};
        legacy.sourceInfo.Anonymous.modeInfoIdx=4;legacy.targetInfo.Anonymous.modeInfoIdx=2;
        let result=compact_topology(Topology{paths:vec![virtual_path,legacy],modes}).unwrap();
        assert_eq!(result.modes.iter().map(|m|m.id).collect::<Vec<_>>(),vec![2,3,4]);
        assert_eq!(unsafe{result.paths[0].sourceInfo.Anonymous.modeInfoIdx},(2<<16)|23);
        assert_eq!(unsafe{result.paths[0].targetInfo.Anonymous.modeInfoIdx},1);
        assert_eq!(source_mode_index(&result.paths[1]),2);
        assert_eq!(target_mode_index(&result.paths[1]),0);
    }
    #[test]
    fn virtual_modes_use_packed_indices_and_clear_only_the_owned_clone_group() {
        let mut path:DISPLAYCONFIG_PATH_INFO=unsafe{zeroed()};
        path.flags=DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
        path.sourceInfo.Anonymous.modeInfoIdx=(7<<16)|3;
        path.targetInfo.Anonymous.modeInfoIdx=(11<<16)|5;
        assert_eq!(source_mode_index(&path),7);assert_eq!(target_mode_index(&path),11);
        set_source_mode_index(&mut path,9).unwrap();
        assert_eq!(source_mode_index(&path),9);
        assert_eq!(unsafe{path.sourceInfo.Anonymous.modeInfoIdx}&0xffff,0xffff);
        assert_eq!(target_mode_index(&path),11);
        path.flags=0;set_source_mode_index(&mut path,13).unwrap();
        assert_eq!(source_mode_index(&path),13);
    }
    #[test]
    fn keeping_the_1080p_sibling_preserves_its_exact_target_and_desktop_image_modes() {
        let mut paths = Vec::new();
        let mut modes = Vec::new();
        for (id, width, height, x, y, num, den) in [
            (1, 3072, 1920, 0, 0, 39192000, 653187),
            (2, 1920, 1080, 538, -1080, 60, 1),
        ] {
            let mut path: DISPLAYCONFIG_PATH_INFO = unsafe { zeroed() };
            path.flags = DISPLAYCONFIG_PATH_ACTIVE | DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
            path.sourceInfo.adapterId = LUID { LowPart: id, HighPart: 0 };
            path.targetInfo.adapterId = path.sourceInfo.adapterId;
            path.targetInfo.id = 256;
            path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL { Numerator: num, Denominator: den };
            set_source_mode_index(&mut path, modes.len()).unwrap();
            let mut source: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
            source.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
            source.adapterId = path.sourceInfo.adapterId;
            source.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
                width, height, position: POINTL { x, y }, pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            };
            modes.push(source);
            let mut target: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
            target.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;
            target.adapterId = path.targetInfo.adapterId;
            target.id = path.targetInfo.id;
            let signal = modes.len() as u32;
            modes.push(target);
            let mut desktop: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
            desktop.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_DESKTOP_IMAGE;
            desktop.adapterId = path.sourceInfo.adapterId;
            path.targetInfo.Anonymous.modeInfoIdx = (signal << 16) | modes.len() as u32;
            modes.push(desktop);
            paths.push(path);
        }
        let original = Topology { paths, modes };
        let key = TargetKey { adapter: (2, 0), target: 256, monitor_path: "owned".into() };
        let expected = unsafe { original.paths[1].targetInfo.Anonymous.modeInfoIdx };
        let spec = Spec { width: 1920, height: 1080, refresh_millihz: 60_000, hdr: false };
        let retained = plan_owned_mode_at(original.clone(), &original, Some(1), &key, spec, true, Some(Position { x: 538, y: -1080 })).unwrap();
        assert_eq!(unsafe { retained.paths[1].targetInfo.Anonymous.modeInfoIdx }, expected);
        assert_eq!(retained.paths[1].targetInfo.refreshRate.Denominator, 1);
        assert_eq!(retained.paths[0].targetInfo.refreshRate.Denominator, 653187);
        let changed = plan_owned_mode_at(original.clone(), &original, Some(1), &key, Spec { refresh_millihz: 60_026, ..spec }, true, None).unwrap();
        assert_eq!(unsafe { changed.paths[1].targetInfo.Anonymous.modeInfoIdx }, DISPLAYCONFIG_PATH_MODE_IDX_INVALID);
    }
    #[test]
    fn auto_enabled_virtual_clone_moves_right_but_editing_an_extended_display_preserves_its_position() {
        let mut paths=Vec::new();let mut modes=Vec::new();
        for (id,width,x,y) in [(1,3072,0,0),(2,1920,0,0)] {
            let mut path:DISPLAYCONFIG_PATH_INFO=unsafe{zeroed()};
            path.flags=DISPLAYCONFIG_PATH_ACTIVE|DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
            path.sourceInfo.adapterId=LUID{LowPart:id,HighPart:0};path.sourceInfo.id=0;
            set_source_mode_index(&mut path,modes.len()).unwrap();
            let mut mode:DISPLAYCONFIG_MODE_INFO=unsafe{zeroed()};mode.infoType=DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
            mode.adapterId=path.sourceInfo.adapterId;mode.id=0;
            mode.Anonymous.sourceMode=DISPLAYCONFIG_SOURCE_MODE{width,height:1080,pixelFormat:DISPLAYCONFIG_PIXELFORMAT_32BPP,position:POINTL{x,y}};
            paths.push(path);modes.push(mode);
        }
        let empty=Topology{paths:Vec::new(),modes:Vec::new()};
        let key=TargetKey{adapter:(2,0),target:256,monitor_path:"generated-owned-target".into()};
        let spec=Spec{width:1920,height:1080,refresh_millihz:60000,hdr:false};
        let planned=plan_owned_mode(Topology{paths,modes},&empty,Some(1),&key,spec,true).unwrap();
        let physical=unsafe{planned.modes[0].Anonymous.sourceMode};let added=unsafe{planned.modes[1].Anonymous.sourceMode};
        assert_eq!((physical.width,physical.position.x,physical.position.y),(3072,0,0));
        assert_eq!((added.position.x,added.position.y),(3072,0));assert_eq!(planned.modes.len(),2);
        let edited=plan_owned_mode(planned,&empty,Some(1),&key,Spec{width:1280,..spec},false).unwrap();
        let source=unsafe{edited.modes[1].Anonymous.sourceMode};
        assert_eq!((source.width,source.position.x,source.position.y),(1280,3072,0));
    }
    #[test]
    fn a_pool_batch_requires_every_exact_claim_before_querying_or_mutating_the_desktop() {
        struct TestClaim;
        impl Claim for TestClaim {}
        let targets:Vec<_>=(0..2).map(|id|Target {
            key:TargetKey{adapter:(0,0),target:id,monitor_path:format!("generated-unpublished-pool-{}",Uuid::new_v4())},
            name:String::new(),source:String::new(),active:true,available:false,actual:Some(Spec::default()),
        }).collect();
        let mut claims:BTreeMap<TargetKey,Box<dyn Claim>>=BTreeMap::new();
        claims.insert(targets[0].key.clone(),Box::new(TestClaim));
        assert!(matches!(deactivate_claimed(&targets,&claims),Err(Error::Claimed)));
    }
    #[test]
    fn named_owner_mutex_serializes_another_process_without_display_changes() {
        let name = format!("Local\\EclipseVirtualDisplayTest-{}", Uuid::new_v4());
        let owner = MutationLock::acquire_named(&name, 100).unwrap();
        let child = |expected: &str| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "virtual_display::windows::tests::named_mutex_child",
                    "--nocapture",
                ])
                .env("ECLIPSE_VDD_MUTEX_TEST_NAME", &name)
                .env("ECLIPSE_VDD_MUTEX_TEST_EXPECT", expected)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        };
        child("busy");
        drop(owner);
        child("free");
    }
    #[test]
    fn named_mutex_child() {
        let Ok(name) = std::env::var("ECLIPSE_VDD_MUTEX_TEST_NAME") else {
            return;
        };
        let acquired = MutationLock::acquire_named(&name, 50);
        match std::env::var("ECLIPSE_VDD_MUTEX_TEST_EXPECT").as_deref() {
            Ok("busy") => assert!(acquired.is_err()),
            Ok("free") => assert!(acquired.is_ok()),
            _ => panic!("missing owned mutex test mode"),
        }
    }
}

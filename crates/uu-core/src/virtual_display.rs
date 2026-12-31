//! Ownership of virtual targets activated by this host process.
//!
//! These operations block and belong on a worker, not the GUI/event-loop thread.
//! Saved definitions are separate from devices: enabling an on-demand display
//! creates its device, disabling removes it while retaining the definition.
//! Legacy backends lease unclaimed inactive targets. Existing active outputs are
//! never adopted. Claims survive external deactivation and failed cleanup.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
};
use uuid::Uuid;

#[cfg(any(windows, test))]
mod capacity_config;
#[cfg(any(windows, test))]
mod capacity_policy;
#[cfg(any(windows, test))]
mod capacity_recovery;
#[cfg(any(windows, test))]
mod color_state;
#[cfg(any(windows, test))]
mod config_apply;
#[cfg(any(windows, test))]
mod demand_ownership;
#[cfg(windows)]
mod install_windows;
#[cfg(windows)]
mod ownership_windows;
pub mod preparation;
mod policy;
mod inspection;
pub use inspection::Inspection;
mod placement;
#[cfg(any(windows,test))]
mod edid;
#[cfg(any(windows, test))]
mod provision_policy;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
pub(crate) use windows::display_hdr;

pub const INSTALL_URL: &str = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DriverFile {
    pub name: String,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DriverPackage {
    pub project: String,
    pub release: String,
    pub driver_version: String,
    pub architecture: String,
    pub license: String,
    pub source_url: String,
    pub url: String,
    pub api_url: String,
    pub zip_sha256: String,
    pub files: Vec<DriverFile>,
}

pub fn driver_package() -> &'static DriverPackage {
    static PACKAGE: OnceLock<DriverPackage> = OnceLock::new();
    PACKAGE.get_or_init(|| {
        serde_json::from_str(include_str!("virtual_display/driver-package.json"))
            .expect("embedded virtual display package manifest")
    })
}

#[cfg(any(windows, test))]
fn read_pinned_package(directory: &std::path::Path) -> Result<Vec<(String, Vec<u8>)>> {
    use std::io::Read;
    let mut files = Vec::new();
    for expected in &driver_package().files {
        let file = std::fs::File::open(directory.join(&expected.name))
            .map_err(|_| Error::Platform(format!("missing driver file {}", expected.name)))?;
        let mut data = Vec::with_capacity(expected.bytes);
        file.take(expected.bytes as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| Error::Platform(format!("cannot read driver file {}", expected.name)))?;
        if data.len() != expected.bytes || hex::encode(Sha256::digest(&data)) != expected.sha256 {
            return Err(Error::Platform(format!(
                "driver file {} does not match the pinned official release",
                expected.name
            )));
        }
        files.push((expected.name.clone(), data));
    }
    Ok(files)
}

/// Explicit elevated first installation. The caller owns download, extraction
/// and the UAC prompt; this function never elevates itself or imports trust roots.
pub fn install_signed(package_directory: &std::path::Path) -> Result<Status> {
    #[cfg(windows)]
    {
        let manager = Manager::shared();
        {
            let ownership = manager.lock()?;
            if manager.backend.on_demand() {
                let package = read_pinned_package(package_directory)?;
                manager.backend.prepare_on_demand(Some(&package))?;
                drop(ownership);
                return manager.status();
            }
            if manager
                .backend
                .preparation_observation()?
                .is_some_and(|observed| observed.driver_present)
            {
                return Err(Error::Platform("an installed driver pool must be prepared through the running background management service".into()));
            }
            manager
                .fresh_install_admission()
                .map_err(|failure| Error::Platform(failure.message))?;
            let package = read_pinned_package(package_directory)?;
            let provider = CapacityProvider {
                manager: &manager,
                leases: ownership.len() as u32,
                initial: None,
                package: Some(&package),
            };
            let status = manager
                .preparation
                .request(&provider, u32::from(manager.limit.load(Ordering::Acquire)).max(1))
                .map_err(|failure| Error::Platform(failure.message))?;
            if status.phase != preparation::Phase::Ready {
                return Err(Error::Preparation(status));
            }
        }
        manager.status()
    }
    #[cfg(not(windows))]
    {
        let _ = package_directory;
        Err(Error::Unsupported)
    }
}

/// Explicit management request for an idle driver pool. Reconfiguration belongs
/// to the protected running host and its session gate; an elevated standalone
/// frontend cannot infer whether that host has active capture sessions.
pub fn prepare() -> Result<()> {
    Manager::shared().prepare_driver()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LeaseId(pub Uuid);

impl fmt::Display for LeaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Owner {
    Manual,
    /// The authenticated connection ID, never a media epoch or a device name.
    Session(Uuid),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
    pub hdr: bool,
}

/// The host strictly validated the alternate rate for this resolution and HDR
/// setting. A new connection must explicitly request and confirm it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshAlternative {
    pub requested: Spec,
    pub available: Spec,
}
impl RefreshAlternative {
    pub(crate) fn nearest_integer(requested: Spec) -> Option<Self> {
        requested.validate().ok()?;
        let rate = (requested.refresh_millihz + 500) / 1000 * 1000;
        if rate == requested.refresh_millihz { return None; }
        let available = Spec { refresh_millihz: rate, ..requested };
        available.validate().ok()?;
        Some(Self { requested, available })
    }
}
impl fmt::Display for RefreshAlternative {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let width = self.requested.width;
        let height = self.requested.height;
        let requested = format!("{:.3}", self.requested.refresh_millihz as f64 / 1000.0);
        let available = format!("{:.3}", self.available.refresh_millihz as f64 / 1000.0);
        f.write_str(&uu_i18n::format!("Windows 无法使用 {width}×{height} 的 {requested} Hz 模式。已验证同一分辨率可使用 {available} Hz。"))
    }
}
impl std::error::Error for RefreshAlternative {}

impl Default for Spec {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            refresh_millihz: 60_000,
            hdr: false,
        }
    }
}

impl Spec {
    pub fn validate(self) -> Result<()> {
        if !(320..=16_384).contains(&self.width)
            || !(200..=16_384).contains(&self.height)
            || !(1_000..=1_000_000).contains(&self.refresh_millihz)
        {
            return Err(Error::InvalidSpec);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub supported: bool,
    pub driver_present: bool,
    pub available_slots: usize,
    /// Live resources currently held by this manager.
    pub leased: usize,
    /// Durable allocations, including persisted displays waiting for recovery.
    #[serde(default)]
    pub allocated: usize,
    #[serde(default)]
    pub keep_after_stream: bool,
    #[serde(default="default_display_limit")]
    pub limit: u16,
    #[serde(default)]
    pub supports_lifetimes: bool,
    #[serde(default)]
    pub supports_configuration: bool,
    #[serde(default)]
    pub supports_catalog:bool,
    #[serde(default)]
    pub on_demand: bool,
    #[serde(default)]
    pub supports_replace: bool,
    pub explanation: String,
    pub install_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparation: Option<preparation::Status>,
}

impl Status {
    /// Older peers do not know the durable allocation counter.
    pub fn allocation_count(&self)->usize {self.allocated.max(self.leased)}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub id: LeaseId,
    pub owner: Owner,
    pub spec: Spec,
    pub actual: Option<Spec>,
    pub name: String,
    /// The GDI source name, usable for capture only when the path is active.
    pub source: String,
    /// Windows is using the device as part of its desktop.
    pub active: bool,
    /// An enumerated device that Windows has left outside the desktop.
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    #[serde(default,skip_serializing_if="is_false")]
    pub persistent: bool,
    /// Desired device state. Disabling unplugs it from Windows.
    #[serde(default="default_true",skip_serializing_if="is_true")]
    pub enabled: bool,
    #[serde(default="default_true",skip_serializing_if="is_true")]
    pub restore_layout: bool,
    /// A failed removal retains ownership; callers can retry the same ID.
    pub cleanup_pending: bool,
    pub last_error: Option<String>,
    /// Friendly name or source of the physical display temporarily replaced by this virtual display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_display: Option<String>,
}

impl Display {
    fn observe(&mut self, target: Option<&Target>) {
        self.active = target.is_some_and(|target| target.active);
        self.detached = target.is_some_and(|target| !target.active);
        self.actual = target.and_then(|target| target.actual);
        if let Some(target) = target.filter(|target| !target.source.is_empty()) {
            self.source.clone_from(&target.source);
        }
    }

    pub fn device_present(&self) -> bool {
        self.active || self.detached
    }
}

/// Host-local preparation inventory. These IDs are not remote control
/// capabilities. Only an explicit host-local management action may prepare one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
    pub name: String,
    pub source: String,
    pub active: bool,
    pub leased: bool,
    pub actual: Option<Spec>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("virtual displays are not supported in this session")]
    Unsupported,
    #[error("install a supported signed virtual display driver first")]
    DriverMissing,
    #[error("no unused connected virtual display slot is available; existing active displays are never taken over")]
    NoAvailableSlot,
    #[error("virtual display preparation: {0:?}")]
    Preparation(preparation::Status),
    #[error("this virtual display is already leased by another host process")]
    Claimed,
    #[error("持久虚拟显示器正在等待 Windows 枚举，原设备已保留，请稍后重试")]
    TargetPending,
    #[error("invalid virtual display size or refresh rate")]
    InvalidSpec,
    #[error("this virtual display belongs to another session or was created manually")]
    WrongOwner,
    #[error("{}", uu_i18n::text("此虚拟显示器的 Windows 设备归属与本配置的登记不符，已保留现有设备。"))]
    DeviceOwnershipChanged,
    #[error("SetDisplayConfig(VALIDATE): Windows error 1610")]
    InvalidDisplayConfiguration,
    #[error(transparent)]
    AlternativeRefresh(#[from] RefreshAlternative),
    #[error("the authenticated connection is closed or has no display owner guard")]
    SessionClosed,
    #[error("the host is stopping and no longer accepts manual virtual displays")]
    HostClosing,
    #[error("the selected virtual display slot is unavailable or already leased")]
    UnknownSlot,
    #[error("the last active desktop display cannot be prepared as a virtual display slot")]
    LastActiveOutput,
    #[error("the host virtual display limit ({limit}) has been reached")]
    LimitReached { limit:u16 },
    #[error("{0}")]
    Platform(String),
    #[error("administrator permission is required to prepare the virtual display driver")]
    AdministratorRequired,
    #[error("virtual display {id} still needs cleanup: {message}")]
    CleanupPending { id: LeaseId, message: String },
}

pub type Result<T> = std::result::Result<T, Error>;
pub const DEFAULT_DISPLAY_LIMIT:u16=16;
/// Current native display catalog and management envelopes contain at most 16 outputs.
pub const MAX_DISPLAY_LIMIT:u16=16;
pub fn default_display_limit()->u16 {DEFAULT_DISPLAY_LIMIT}
fn is_false(value:&bool)->bool{!*value}
fn default_true()->bool {true}
fn is_true(value:&bool)->bool {*value}

#[derive(Clone,Copy,Debug,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct Position { x:i32, y:i32 }

// Full target identity remains host-private. In particular, a remote caller
// cannot turn an arbitrary adapter/target number into a cleanup capability.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct TargetKey {
    adapter: (u32, i32),
    target: u32,
    monitor_path: String,
}

impl TargetKey {
    fn slot_id(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.adapter.0.to_le_bytes());
        digest.update(self.adapter.1.to_le_bytes());
        digest.update(self.target.to_le_bytes());
        digest.update(self.monitor_path.as_bytes());
        hex::encode(digest.finalize())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    key: TargetKey,
    name: String,
    source: String,
    active: bool,
    available: bool,
    actual: Option<Spec>,
}

struct Inventory {
    supported: bool,
    driver_present: bool,
    targets: Vec<Target>,
    explanation: Option<String>,
}

struct ActivationFailure {
    message: String,
    /// True once our SetDisplayConfig APPLY was submitted, even if it failed.
    /// A validation or precondition failure does not authorize cleanup; after
    /// submission, ownership lasts until exact target cleanup is verified.
    activated: bool,
}

/// Retained through activation, rollback and removal, including inactive periods.
/// Dropping this guard releases only this process's claim on the exact target.
trait Claim: Send + Sync {}

struct ReplacedAllocation {
    target: Target,
    claim: Box<dyn Claim>,
    replaced_label: String,
    replaced_source: String,
}

trait Backend: Send + Sync {
    fn on_demand(&self) -> bool { false }
    fn supports_replace(&self) -> bool { false }
    fn allocate_replacing(
        &self,
        _id: LeaseId,
        _name: &str,
        _spec: Spec,
        _target_source: &str,
        _existing: &[(TargetKey, Spec)],
    ) -> Result<ReplacedAllocation> {
        Err(Error::Unsupported)
    }
    /// Deactivates a target, and if it temporarily replaced a physical monitor,
    /// restores that physical monitor and returns its active capture source name.
    fn deactivate_restoring(&self, key: &TargetKey) -> Result<Option<String>> {
        self.deactivate(key)?;
        Ok(None)
    }
    fn configure_store(&self, _directory:&std::path::Path, _saved:&[TargetKey], _retained:&[LeaseId]) -> Result<()> { Ok(()) }
    fn prepare_on_demand(&self, _package:Option<&[(String,Vec<u8>)]>) -> Result<()> { Err(Error::Unsupported) }
    fn check_driver_reinstall(&self, _captures: &[(String, Option<String>)]) -> Result<()> { Err(Error::Unsupported) }
    fn reinstall_driver(&self, _package: &[(String, Vec<u8>)]) -> Result<()> { Err(Error::Unsupported) }
    /// Claim an existing device by logical identity without changing its
    /// Windows desktop membership, mode, or position.
    fn adopt_existing(&self, _id: LeaseId) -> Result<Option<(Target, Box<dyn Claim>)>> { Ok(None) }
    /// Adopt an output whose saved identity was recorded by policy. Platforms
    /// with a native per-device ownership store ignore the hint.
    fn adopt_saved(
        &self,
        id: LeaseId,
        _key: &TargetKey,
        _spec: Spec,
        _position: Option<Position>,
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        self.adopt_existing(id)
    }
    fn allocate(&self, _id:LeaseId) -> Result<Option<(Target,Box<dyn Claim>)>> { Ok(None) }
    fn allocate_configured(&self,id:LeaseId,_name:&str,_spec:Spec,_position:Option<Position>,_existing:&[(TargetKey,Spec)]) -> Result<Option<(Target,Box<dyn Claim>)>> {self.allocate(id)}
    /// May allocate one device only after observing a truly empty desktop.
    /// This admission path must never install or download a driver.
    fn allocate_headless(
        &self,
        _id: LeaseId,
        _name: &str,
        _spec: Spec,
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        Ok(None)
    }
    fn allocation_configures_mode(&self)->bool {false}
    /// Verify the claimed target disappeared before its claim can be released
    /// and the saved display reacquired. Missing topology alone is insufficient.
    fn check_missing_target(&self, _id: LeaseId, _key: &TargetKey) -> Result<()> {
        Err(Error::UnknownSlot)
    }
    fn position(&self,_key:&TargetKey)->Result<Option<Position>> {Ok(None)}
    fn rename(&self,_key:&TargetKey,_name:&str)->Result<()> {Ok(())}
    /// Finish this process's earlier partial mutation before admitting another.
    /// Read-only inventory/status calls do not trigger recovery.
    fn recover(&self) -> Result<()> {
        Ok(())
    }
    fn recover_capacity(
        &self,
        checkpoint: &(dyn Fn() -> preparation::Result<()> + Sync),
    ) -> preparation::Result<()> {
        checkpoint()?;
        self.recover()
            .map_err(|error| preparation::Failure::unchanged(error.to_string()))
    }
    fn claim(&self, key: &TargetKey) -> Result<Box<dyn Claim>>;
    fn is_claimed(&self, key: &TargetKey) -> Result<bool>;
    /// Supply an unused target without adopting or reconfiguring existing output.
    /// Success means it can be freshly enumerated; failures must own their rollback.
    fn provision(&self) -> Result<()> {
        Err(Error::NoAvailableSlot)
    }
    fn inventory(&self) -> Result<Inventory>;
    /// Stop backend-owned platform resources at final process shutdown.
    fn shutdown(&self) {}
    fn preparation_observation(&self) -> Result<Option<preparation::Observation>> {
        Ok(None)
    }
    fn preparation_authorized(&self) -> bool {
        false
    }
    fn download_capacity_driver(&self) -> preparation::Result<Vec<(String, Vec<u8>)>> {
        Err(preparation::Failure::unchanged(
            "driver preparation is unavailable on this platform",
        ))
    }
    fn prepare_capacity(
        &self,
        _minimum: u32,
        _package: Option<&[(String, Vec<u8>)]>,
        _checkpoint: &(dyn Fn() -> preparation::Result<()> + Sync),
    ) -> preparation::Result<()> {
        Err(preparation::Failure::unchanged(
            "driver capacity preparation is unavailable on this platform",
        ))
    }
    fn activate(
        &self,
        key: &TargetKey,
        spec: Spec,
    ) -> std::result::Result<Target, ActivationFailure>;
    /// Changes only an already claimed target, retaining its desktop position.
    fn reconfigure(&self, _key:&TargetKey, _spec:Spec)->std::result::Result<Target,ActivationFailure> {
        Err(ActivationFailure{message:"display mode editing is unavailable".into(),activated:false})
    }
    fn deactivate(&self, key: &TargetKey) -> Result<()>;
    fn prepare(&self, key: &TargetKey) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionDisplayLifetime {
    /// A temporary display definition can be enabled again by a later stream.
    Temporary,
    Persistent,
    /// A new display used only for this connection, with no saved definition.
    Transient,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryOrigin { Configured, Headless, Transient }

struct Entry {
    _claim: Box<dyn Claim>,
    target: TargetKey,
    display: Display,
    explicit_temporary: bool,
    origin: EntryOrigin,
    replaced_source: Option<String>,
}

/// One process-wide owner for manual and authenticated-session display leases.
/// All requests and readbacks are serialized, including failure cleanup.
pub struct Manager {
    backend: Box<dyn Backend>,
    entries: Mutex<BTreeMap<LeaseId, Entry>>,
    sessions: Mutex<BTreeMap<Uuid, Weak<AtomicBool>>>,
    viewers:Mutex<BTreeMap<Uuid,std::collections::BTreeSet<LeaseId>>>,
    manual_closing: AtomicBool,
    preparation: preparation::Coordinator,
    preparation_owner: AtomicBool,
    editing_mode: AtomicBool,
    hosts: Mutex<Vec<Weak<crate::shared_host::SessionGate>>>,
    policy: Mutex<policy::State>,
    limit: std::sync::atomic::AtomicU16,
}
struct LayoutChange<'a>(&'a AtomicBool);
impl Drop for LayoutChange<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Manager {
    pub fn shared() -> Arc<Self> {
        static MANAGER: OnceLock<Arc<Manager>> = OnceLock::new();
        MANAGER
            .get_or_init(|| {
                #[cfg(windows)]
                let backend: Box<dyn Backend> = Box::new(windows::Windows::default());
                #[cfg(target_os = "linux")]
                let backend: Box<dyn Backend> = Box::new(linux::Linux::default());
                #[cfg(not(any(windows, target_os = "linux")))]
                let backend: Box<dyn Backend> = Box::new(Unsupported);
                Arc::new(Self {
                    backend,
                    entries: Mutex::new(BTreeMap::new()),
                    sessions: Mutex::new(BTreeMap::new()),
                    viewers:Mutex::default(),
                    manual_closing: AtomicBool::new(false),
                    preparation: preparation::Coordinator::default(),
                    preparation_owner: AtomicBool::new(false),
                    editing_mode: AtomicBool::new(false),
                    hosts: Mutex::default(),
                    policy: Mutex::default(),
                    limit: std::sync::atomic::AtomicU16::new(DEFAULT_DISPLAY_LIMIT),
                })
            })
            .clone()
    }

    /// Only the protected service-session entry calls this after verifying its
    /// LocalSystem identity, console session, stop event and installed path.
    /// A foreground helper must never impersonate a running host's idle state.
    pub fn enable_service_preparation(&self) -> Result<()> {
        #[cfg(windows)]
        {
            crate::service_admin::windows::require_administrator()
                .map_err(|_| Error::AdministratorRequired)?;
            let user = crate::service_admin::windows::process_user(unsafe {
                windows_sys::Win32::System::Threading::GetCurrentProcess()
            })
            .map_err(|e| Error::Platform(e.to_string()))?;
            if user != "S-1-5-18" {
                return Err(Error::AdministratorRequired);
            }
            self.preparation_owner.store(true, Ordering::Release);
            Ok(())
        }
        #[cfg(not(windows))]
        {
            Err(Error::Unsupported)
        }
    }
    /// The standalone first-install helper has no running host's activity gate.
    /// Never infer that another host is idle from this process's empty sessions.
    fn fresh_install_admission(&self) -> preparation::Result<()> {
        if self.preparation_owner.load(Ordering::Acquire) {
            return Ok(());
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
            use windows_sys::Win32::System::Services::SERVICE_STOPPED;
            match crate::service_admin::windows::status() {
                Ok(SERVICE_STOPPED)=>Ok(()),
                Err(error) if error.downcast_ref::<std::io::Error>().and_then(std::io::Error::raw_os_error)==Some(ERROR_SERVICE_DOES_NOT_EXIST as i32)=>Ok(()),
                Ok(_)=>Err(preparation::Failure::unchanged("the background service is active; prepare virtual displays through its administrator IPC")),
                Err(error)=>Err(preparation::Failure::unchanged(format!("cannot verify that the background service is stopped: {error:#}"))),
            }
        }
        #[cfg(not(windows))]
        {
            Err(preparation::Failure::unchanged(
                "standalone driver installation is only supported on Windows",
            ))
        }
    }
    pub(crate) fn register_host(&self, gate: &Arc<crate::shared_host::SessionGate>) {
        if let Ok(mut hosts) = self.hosts.lock() {
            hosts.retain(|host| host.strong_count() != 0);
            let gate = Arc::downgrade(gate);
            if !hosts.iter().any(|host| host.ptr_eq(&gate)) {
                hosts.push(gate);
            }
        }
    }
    fn preparation_streams(&self, initial: Option<&str>) -> u32 {
        self.hosts
            .lock()
            .map(|hosts| {
                hosts
                    .iter()
                    .filter_map(Weak::upgrade)
                    .map(|gate| gate.preparation_activity(initial))
                    .fold(0u32, u32::saturating_add)
            })
            .unwrap_or(u32::MAX)
    }
    pub(crate) fn preparation_in_flight(&self) -> bool {
        self.preparation.in_flight() || self.editing_mode.load(Ordering::Acquire)
    }
    /// Blocks until any in-flight display layout mutation (such as an atomic
    /// physical-display replace or restore) has finished and staged its target
    /// source on the active session.
    pub(crate) fn wait_layout_change(&self) {
        drop(self.entries.lock());
    }
    fn begin_layout_change(&self) -> Result<LayoutChange<'_>> {
        if self.editing_mode.swap(true, Ordering::AcqRel) {
            return Err(Error::Platform("another virtual display edit is running".into()));
        }
        Ok(LayoutChange(&self.editing_mode))
    }
    /// Passive catalogs keep their last committed snapshot during display
    /// changes. Hold the same ownership lock through observation/publication;
    /// the callback must not reenter this manager.
    pub(crate) fn try_read_display_configuration<T>(&self, read: impl FnOnce(&dyn Fn(&str) -> bool) -> T) -> Option<T> {
        let entries = self.entries.try_lock().ok()?;
        Some(read(&|monitor_id| Self::reusable_output(&entries, monitor_id)))
    }
    /// Strict capture confirmation runs on a blocking worker. Wait for any
    /// simultaneous display creation and observe only its committed topology.
    pub(crate) fn read_display_configuration<T>(&self, transient: Option<LeaseId>, read: impl FnOnce(&dyn Fn(&str) -> bool) -> T) -> Result<T> {
        let entries = self.lock()?;
        Ok(read(&|monitor_id| match transient {
            Some(id) => entries.get(&id).is_some_and(|entry| {
                entry.origin == EntryOrigin::Transient && !entry.display.cleanup_pending
                    && crate::native_displays::monitor_id(&entry.target.monitor_path) == monitor_id
            }),
            None => Self::reusable_output(&entries, monitor_id),
        }))
    }
    fn reusable_output(entries: &BTreeMap<LeaseId, Entry>, monitor_id: &str) -> bool {
        !entries.values().any(|entry| {
            (!entry.display.persistent || entry.display.cleanup_pending)
                && crate::native_displays::monitor_id(&entry.target.monitor_path) == monitor_id
        })
    }
    fn next_display_name(&self,entries:&BTreeMap<LeaseId,Entry>)->Result<String> {
        const NAMES:[&str;16]=["Athena","Apollo","Artemis","Zeus","Hera","Poseidon","Demeter","Ares",
            "Hermes","Hephaestus","Hestia","Dionysus","Persephone","Hades","Helios","Selene"];
        let saved=self.saved_records()?;
        let used:std::collections::BTreeSet<_>=entries.values().map(|entry|entry.display.name.to_lowercase())
            .chain(saved.iter().map(|display|display.name.to_lowercase())).collect();
        // Saved-but-disconnected displays reserve their names too. Keep this
        // host-owned metadata separate from the driver's capture identity.
        for suffix in 1..=used.len()+1 {
            for name in NAMES {
                let candidate=if suffix==1 {format!("{name} {}", ["Luna","Sirius","Vega","Orion","Lyra","Io","Nova","Polaris","Titan","Io","Ceres","Sol","Io","Pluto","Sol","Vega"][NAMES.iter().position(|n|*n==name).unwrap()])}else{format!("{name} {suffix}")};
                if !used.contains(&candidate.to_lowercase()) {return Ok(candidate);}
            }
        }
        unreachable!("more candidates than reserved names")
    }
    pub(crate) fn has_queued_preparation(&self) -> bool {
        self.preparation.queued()
    }
    pub fn preparation_status(&self) -> Result<Option<preparation::Status>> {
        let entries = self.lock()?;
        if self.backend.preparation_observation()?.is_none() {
            return Ok(None);
        }
        self.preparation
            .inspect(&CapacityProvider {
                manager: self,
                leases: entries.len() as u32,
                initial: None,
                package: None,
            })
            .map(Some)
            .map_err(|failure| Error::Platform(failure.message))
    }
    pub fn resume_preparation(&self) -> Result<Option<preparation::Status>> {
        let entries = self.lock()?;
        if self.manual_closing.load(Ordering::Acquire) {
            return Err(Error::HostClosing);
        }
        if self.backend.preparation_observation()?.is_none() {
            return Ok(None);
        }
        let provider=CapacityProvider {
            manager:self,leases:entries.len() as u32,initial:None,package:None,
        };
        let result=if self.preparation.recovery_queued() {
            self.preparation.recover(&provider,||self.backend.recover_capacity(&||preparation::Provider::host_idle(&provider)))
        } else {self.preparation.resume(&provider)};
        result
            .map(Some)
            .map_err(|failure| Error::Platform(failure.message))
    }
    pub fn recover_preparation(&self) -> Result<Option<preparation::Status>> {
        let entries = self.lock()?;
        if self.manual_closing.load(Ordering::Acquire) {return Err(Error::HostClosing);}
        if self.backend.on_demand() { self.backend.prepare_on_demand(None)?; return Ok(None); }
        if self.backend.preparation_observation()?.is_none() {
            return Ok(None);
        }
        let provider = CapacityProvider {
            manager: self,
            leases: entries.len() as u32,
            initial: None,
            package: None,
        };
        self.preparation.queue_recovery();
        self.preparation
            .recover(&provider, || {
                self.backend
                    .recover_capacity(&|| preparation::Provider::host_idle(&provider))
            })
            .map(Some)
            .map_err(|failure| Error::Platform(failure.message))
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<LeaseId, Entry>>> {
        self.entries
            .lock()
            .map_err(|_| Error::Platform("display manager ownership state is poisoned".into()))
    }

    fn prepare_driver(&self) -> Result<()> {
        let _ownership = self.lock()?;
        if self.manual_closing.load(Ordering::Acquire) {
            return Err(Error::HostClosing);
        }
        if self.backend.on_demand() { return self.backend.prepare_on_demand(None); }
        if self.backend.preparation_observation()?.is_some() {
            let status = self
                .preparation
                .request(
                    &CapacityProvider {
                        manager: self,
                        leases: _ownership.len() as u32,
                        initial: None,
                        package: None,
                    },
                    u32::from(self.limit.load(Ordering::Acquire)).max(1),
                )
                .map_err(|failure| Error::Platform(failure.message))?;
            if status.phase == preparation::Phase::Ready {
                return Ok(());
            }
            return Err(Error::Preparation(status));
        }
        self.backend.recover()?;
        let inventory = self.backend.inventory()?;
        for target in inventory.targets {
            if target.available && !target.active && !self.backend.is_claimed(&target.key)? {
                return Ok(());
            }
        }
        self.backend.provision()
    }

    /// Explicit host-local preparation: the user selects this exact existing
    /// virtual screen and agrees to disconnect it for future Eclipse leases.
    /// Never call automatically, and never expose via the streaming control
    /// channel. Remote `create` continues to require an inactive slot.
    pub fn prepare_slot(&self, id: &str) -> Result<()> {
        let entries = self.lock()?;
        if self.manual_closing.load(Ordering::Acquire) {
            return Err(Error::HostClosing);
        }
        self.backend.recover()?;
        let target = self
            .backend
            .inventory()?
            .targets
            .into_iter()
            .find(|target| {
                target.key.slot_id() == id
                    && !entries.values().any(|entry| entry.target == target.key)
            })
            .ok_or(Error::UnknownSlot)?;
        let _claim = self.backend.claim(&target.key)?;
        self.backend.prepare(&target.key)
    }

    pub fn create(&self, owner: Owner, spec: Spec) -> Result<Display> {
        self.create_with_context(owner, spec, None)
    }
    /// Policy limits new allocations, never removes existing or saved targets.
    pub fn set_limit(&self,limit:u16)->Result<()> {
        if limit>MAX_DISPLAY_LIMIT {return Err(Error::Platform("virtual display limit exceeds the native catalog budget".into()));}
        let _entries=self.lock()?;
        self.limit.store(MAX_DISPLAY_LIMIT,Ordering::Release);
        self.preparation.limit_changed(u32::from(MAX_DISPLAY_LIMIT));
        Ok(())
    }
    /// Remote management changes the same canonical service setting used by
    /// the host settings page, rather than an in-memory value that disappears
    /// when the background service restarts.
    pub fn set_limit_persisted(&self,limit:u16)->Result<()> {
        let directory=self.policy.lock().map_err(|_| Error::Platform("saved display policy is poisoned".into()))?.directory();
        if let Some(directory)=directory {
            crate::device_book::Store::open(directory).and_then(|store|store.edit(|book|{
                book.sharing.virtual_display_limit=MAX_DISPLAY_LIMIT;
                Ok(())
            })).map_err(|error|Error::Platform(error.to_string()))?;
        }
        self.set_limit(limit)
    }
    pub fn create_for_session(&self,owner:Uuid,spec:Spec,persistent:bool,context:Option<&str>)->Result<Display> {
        self.create_for_session_lifetime(owner,spec,if persistent {SessionDisplayLifetime::Persistent} else {SessionDisplayLifetime::Temporary},context)
    }
    pub(crate) fn create_for_session_lifetime(&self,owner:Uuid,spec:Spec,lifetime:SessionDisplayLifetime,context:Option<&str>)->Result<Display> {
        self.create_target(Owner::Session(owner),spec,context,None,Some(lifetime))
    }
    pub fn create_with_context(
        &self,
        owner: Owner,
        spec: Spec,
        initial_session: Option<&str>,
    ) -> Result<Display> {
        self.create_target(owner,spec,initial_session,None,None)
    }
    /// Creates a transient virtual display matching `spec` that temporarily
    /// replaces the active physical display identified by `target_source` at
    /// its corresponding multi-monitor layout position.
    pub fn replace_for_session(
        &self,
        owner: Uuid,
        spec: Spec,
        target_source: &str,
        on_committed: impl FnOnce(&str),
    ) -> Result<Display> {
        spec.validate()?;
        if target_source.is_empty()
            || target_source.len() > 384
            || target_source.chars().any(char::is_control)
        {
            return Err(Error::Platform(uu_i18n::text("无法识别要替换的当前显示器").into()));
        }
        if !self.backend.supports_replace() {
            return Err(Error::Unsupported);
        }
        self.ensure_catalog()?;
        let mut entries = self.lock()?;
        self.require_open_session(owner)?;
        if entries.values().any(|entry| entry.display.source == target_source) {
            return Err(Error::Platform(uu_i18n::text("当前画面已是虚拟显示器，无需再次替换").into()));
        }
        if entries
            .values()
            .any(|entry| entry.replaced_source.as_deref() == Some(target_source))
        {
            return Err(Error::Platform(uu_i18n::text("该物理显示器已被替换").into()));
        }
        let limit = self.limit.load(Ordering::Acquire);
        if self.allocated_count(&entries)? >= usize::from(limit) {
            return Err(Error::LimitReached { limit });
        }
        let id = LeaseId(Uuid::new_v4());
        let display_name = self.next_display_name(&entries)?;
        self.backend.recover()?;
        let _edit = self.begin_layout_change()?;
        let existing: Vec<_> = entries
            .values()
            .filter(|e| !e.display.cleanup_pending)
            .map(|e| (e.target.clone(), e.display.spec))
            .collect();
        let allocated = self.backend.allocate_replacing(
            id,
            &display_name,
            spec,
            target_source,
            &existing,
        )?;
        let display = Display {
            id,
            owner: Owner::Session(owner),
            spec,
            actual: allocated.target.actual,
            name: display_name,
            source: allocated.target.source.clone(),
            active: allocated.target.active,
            detached: !allocated.target.active,
            persistent: false,
            enabled: true,
            restore_layout: false,
            cleanup_pending: false,
            last_error: None,
            replaced_display: Some(allocated.replaced_label),
        };
        entries.insert(
            id,
            Entry {
                _claim: allocated.claim,
                target: allocated.target.key,
                display: display.clone(),
                explicit_temporary: true,
                origin: EntryOrigin::Transient,
                replaced_source: Some(allocated.replaced_source),
            },
        );
        self.track_source_locked(&entries, owner, &display.source)?;
        on_committed(&display.source);
        Ok(display)
    }
    /// Removes a replacement virtual display and restores the physical display
    /// it temporarily replaced, returning the restored physical capture source.
    pub fn restore_replaced(
        &self,
        id: LeaseId,
        owner: Option<Owner>,
        on_committed: impl FnOnce(Option<&str>),
    ) -> Result<Option<String>> {
        let mut entries = self.lock()?;
        if !entries
            .get(&id)
            .is_some_and(|entry| entry.replaced_source.is_some())
        {
            return Err(Error::UnknownSlot);
        }
        let restored = self.remove_locked_returning(&mut entries, id, owner, true)?;
        on_committed(restored.as_deref());
        Ok(restored)
    }
    fn create_restored(&self, id: LeaseId) -> Result<Option<Display>> {
        self.ensure_catalog()?;
        let mut entries = self.lock()?;
        if entries.contains_key(&id) {
            return Ok(None);
        }
        let Some(saved) = self.saved_records()?.into_iter()
            .find(|saved| saved.id == id.0 && saved.enabled && saved.persistent)
        else {
            return Ok(None);
        };
        self.create_target_locked(&mut entries, Owner::Manual, saved.spec, None, Some(&saved), None).map(Some)
    }
    fn create_target(&self,owner:Owner,spec:Spec,initial_session:Option<&str>,saved:Option<&policy::SavedDisplay>,retention:Option<SessionDisplayLifetime>)->Result<Display> {
        spec.validate()?;
        self.ensure_catalog()?;
        let mut entries = self.lock()?;
        self.create_target_locked(&mut entries, owner, spec, initial_session, saved, retention)
    }
    fn create_target_locked(
        &self,
        entries: &mut BTreeMap<LeaseId, Entry>,
        owner: Owner,
        spec: Spec,
        initial_session: Option<&str>,
        saved: Option<&policy::SavedDisplay>,
        retention: Option<SessionDisplayLifetime>,
    ) -> Result<Display> {
        if owner == Owner::Manual && self.manual_closing.load(Ordering::Acquire) {
            return Err(Error::HostClosing);
        }
        if let Owner::Session(id) = owner {
            self.require_open_session(id)?;
        }
        // A temporary connection enables an idle matching definition again.
        // Its normal disconnect preserves that definition, so repeated use of
        // the stream + button must not fill the sixteen-row catalog.
        let reusable=if saved.is_none()&&self.backend.on_demand()&&matches!(owner,Owner::Session(_))&&retention==Some(SessionDisplayLifetime::Temporary) {
            self.saved_records()?.into_iter().find(|r|!r.enabled&&!r.persistent&&r.spec==spec&&!entries.contains_key(&LeaseId(r.id)))
        }else{None};
        let saved=saved.or(reusable.as_ref());
        let transient = retention == Some(SessionDisplayLifetime::Transient);
        let limit=self.limit.load(Ordering::Acquire);
        if !transient && saved.is_none() && self.saved_records()?.len()>=usize::from(MAX_DISPLAY_LIMIT) {return Err(Error::LimitReached{limit:MAX_DISPLAY_LIMIT});}
        if saved.is_none_or(|s|!s.enabled) && self.allocated_count(entries)? >=usize::from(limit) {return Err(Error::LimitReached{limit});}
        let id = LeaseId(saved.map_or_else(Uuid::new_v4,|s|s.id));
        if let Some(saved) = saved.filter(|saved| saved.enabled) {
            if let Some(display) = self.adopt_saved_locked(entries, saved)? {
                return Ok(display);
            }
        }
        // Validate metadata before publishing any Windows device.
        let display_name = match saved.filter(|s|!s.name.is_empty()) {Some(saved)=>saved.name.clone(),None=>self.next_display_name(entries)?};
        let preparation_before = self.backend.preparation_observation()?;
        if self.preparation.recovery_pending()
            || preparation_before.is_some_and(|state| state.recovery_pending)
        {
            // Recovery is a separate explicit action. Create must not retire an
            // interrupted installation and silently start another one.
            let status = self
                .preparation
                .inspect(&CapacityProvider {
                    manager: self,
                    leases: entries.len() as u32,
                    initial: initial_session,
                    package: None,
                })
                .map_err(|failure| Error::Platform(failure.message))?;
            if status.phase==preparation::Phase::RecoveryPending {return Err(Error::Preparation(status));}
        }
        self.backend.recover()?;
        let capacity = self.backend.preparation_observation()?;
        // Reuse an already safe slot immediately, even during another stream.
        // Pool expansion is an independent idle-only intent, never a condition
        // for consuming existing capacity.
        let position=saved.filter(|s|s.restore_layout).and_then(|s|s.position);
        let existing:Vec<_>=entries.values().filter(|e|!e.display.cleanup_pending).map(|e|(e.target.clone(),e.display.spec)).collect();
        let allocated = self.backend.allocate_configured(id,&display_name,spec,position,&existing)?;
        let restored=if self.backend.on_demand() { allocated } else if let Some(saved)=saved {
            let targets=self.backend.inventory()?.targets;
            let matching:Vec<_>=targets.into_iter().filter(|t|t.key.monitor_path==saved.target.monitor_path&&t.key.target==saved.target.target).collect();
            if matching.len()>1{return Err(Error::Platform("saved virtual target is ambiguous".into()));}
            if let Some(target)=matching.into_iter().next() {
                if !target.available || entries.values().any(|e|e.target==target.key){return Err(Error::Claimed);}
                let claim=self.backend.claim(&target.key)?;
                let target=self.backend.inventory()?.targets.into_iter().find(|t|t.key==target.key).ok_or(Error::UnknownSlot)?;
                Some((target,claim))
            }else{None}
        }else{None};
        let mut selected = if restored.is_some(){restored}else{match self.claim_available(entries) {
            Err(Error::DriverMissing) if saved.is_some()=>return Err(Error::DriverMissing),
            Err(Error::DriverMissing) if capacity.is_some()=>None,
            result=>result?,
        }};
        if selected.is_none() {
            if let Some(capacity) = capacity {
                if saved.is_some()&&!capacity.driver_present{return Err(Error::DriverMissing);}
                // Reserve only the configured creation limit. Existing pools
                // are reused without growth; capacity is never a hidden batch.
                let minimum = u32::from(limit).max(1);
                let status = self
                    .preparation
                    .request(
                        &CapacityProvider {
                            manager: self,
                            leases: entries.len() as u32,
                            initial: initial_session,
                            package: None,
                        },
                        minimum,
                    )
                    .map_err(|failure| Error::Platform(failure.message))?;
                if status.phase != preparation::Phase::Ready {
                    return Err(Error::Preparation(status));
                }
                selected = self.claim_available(entries)?;
            } else {
                self.backend.provision()?;
                selected = self.claim_available(&entries)?;
            }
        }
        let (target, claim) = selected.ok_or(Error::NoAvailableSlot)?;
        let mut display = Display {
            id,
            owner,
            spec,
            actual: target.actual,
            name: display_name,
            source: target.source.clone(),
            active: false,
            detached: false,
            persistent:saved.is_some_and(|s|s.persistent)||retention==Some(SessionDisplayLifetime::Persistent),
            enabled:true,restore_layout:saved.is_none_or(|s|s.restore_layout),
            cleanup_pending: false,
            last_error: None,
            replaced_display: None,
        };
        let activation=if self.backend.allocation_configures_mode() {Ok(target.clone())}else if self.backend.on_demand()&&saved.is_some()&&target.active&&target.actual==Some(spec) {Ok(target.clone())}else if self.backend.on_demand()&&saved.is_some()&&target.active {self.backend.reconfigure(&target.key,spec)}else if self.backend.on_demand() {self.backend.activate(&target.key,spec)}else if saved.is_some()&&target.active {Ok(target.clone())}else{self.backend.activate(&target.key,spec)};
        match activation {
            Ok(observed) => {
                display.observe(Some(&observed));
                let catalog_bound=self.policy.lock().map_err(|_|Error::Platform("saved display policy is poisoned".into()))?.directory().is_some();
                if !transient && (catalog_bound || display.persistent) {
                    let position = self.backend.position(&target.key).unwrap_or_else(|error| {
                        tracing::warn!(%error, "display position was not recorded");
                        None
                    }).or_else(|| saved.and_then(|saved| saved.position));
                    let record=policy::SavedDisplay{id:id.0,spec,target:target.key.clone(),name:display.name.clone(),enabled:true,persistent:display.persistent,restore_layout:display.restore_layout,position};
                    if let Err(error)=self.saved_file().and_then(|file|file.save(record)) {
                        if let Err(cleanup)=self.backend.deactivate(&target.key) {
                            display.cleanup_pending=true;
                            let message=format!("{error}; rollback: {cleanup}");
                            display.last_error=Some(message.clone());
                            entries.insert(id,Entry{_claim:claim,target:target.key,display,explicit_temporary:false,origin:EntryOrigin::Configured,replaced_source:None});
                            return Err(Error::CleanupPending{id,message});
                        }
                        return Err(error);
                    }
                }
                entries.insert(
                    id,
                    Entry {
                        _claim: claim,
                        target: target.key,
                        display: display.clone(),
                        explicit_temporary:transient||retention==Some(SessionDisplayLifetime::Temporary)||saved.is_some_and(|s|!s.persistent),
                        origin: if transient {EntryOrigin::Transient} else {EntryOrigin::Configured},
                        replaced_source: None,
                    },
                );
                Ok(display)
            }
            Err(failure) => {
                if !failure.activated && !self.backend.on_demand() {
                    return Err(Error::Platform(failure.message));
                }
                match self.backend.deactivate(&target.key) {
                    Ok(()) => Err(Error::Platform(failure.message)),
                    Err(cleanup) => {
                        display.active = true;
                        display.cleanup_pending = true;
                        let message = format!("{}; rollback: {cleanup}", failure.message);
                        display.last_error = Some(message.clone());
                        entries.insert(
                            id,
                            Entry {
                                _claim: claim,
                                target: target.key,
                                display,
                                explicit_temporary:false,
                                origin: if transient {EntryOrigin::Transient} else {EntryOrigin::Configured},
                                replaced_source: None,
                            },
                        );
                        Err(Error::CleanupPending { id, message })
                    }
                }
            }
        }
    }

    fn claim_available(
        &self,
        entries: &BTreeMap<LeaseId, Entry>,
    ) -> Result<Option<(Target, Box<dyn Claim>)>> {
        let inventory = self.backend.inventory()?;
        if !inventory.supported {
            return Err(Error::Unsupported);
        }
        if !inventory.driver_present {
            return Err(Error::DriverMissing);
        }
        for target in inventory.targets {
            if !target.available
                || target.active
                || entries.values().any(|entry| entry.target == target.key)
            {
                continue;
            }
            match self.backend.claim(&target.key) {
                Ok(claim) => return Ok(Some((target, claim))),
                // A different process may claim after our inventory. Try other
                // targets; errors establishing ownership still fail closed.
                Err(Error::Claimed) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    pub fn remove(&self, id: LeaseId) -> Result<()> {
        self.remove_owned(id, None, true)
    }

    /// The authenticated remote control path must use this ownership check.
    pub fn remove_session(&self, session_id: Uuid, id: LeaseId) -> Result<()> {
        self.remove_owned(id, Some(Owner::Session(session_id)), true)
    }

    fn remove_owned(&self, id: LeaseId, owner: Option<Owner>, delete:bool) -> Result<()> {
        let mut entries = self.lock()?;
        self.remove_locked(&mut entries, id, owner, delete)
    }

    fn remove_locked(
        &self,
        entries: &mut BTreeMap<LeaseId, Entry>,
        id: LeaseId,
        owner: Option<Owner>,
        delete: bool,
    ) -> Result<()> {
        self.remove_locked_returning(entries, id, owner, delete).map(|_| ())
    }

    fn remove_locked_returning(
        &self,
        entries: &mut BTreeMap<LeaseId, Entry>,
        id: LeaseId,
        owner: Option<Owner>,
        delete: bool,
    ) -> Result<Option<String>> {
        if owner.is_none() && !entries.contains_key(&id) {
            if let Some(saved) = self.saved_records()?.into_iter().find(|saved| saved.id == id.0 && saved.enabled) {
                // A disable arriving before startup recovery still unplugs
                // an installed device instead of only changing the file.
                self.adopt_saved_locked(entries, &saved)?;
            }
        }
        let Some(entry) = entries.get_mut(&id) else {
            if owner.is_none() && self.saved_records()?.iter().any(|saved|saved.id==id.0) {if delete {self.forget_saved(id)?;}else{self.mark_disabled(id,None)?;}}
            return Ok(None);
        };
        if owner.is_some_and(|owner| owner != entry.display.owner) {
            return Err(Error::WrongOwner);
        }
        if entry.origin == EntryOrigin::Configured {
            let position=self.backend.position(&entry.target)?;
            // Commit intent before unplugging. An IO failure leaves working
            // hardware intact; retries never depend on a second metadata write.
            if delete {self.forget_saved(id)?;}
            else if self.manual_closing.load(Ordering::Acquire)&&entry.display.persistent {}
            else {self.mark_disabled(id,position)?;}
        }
        match self.backend.deactivate_restoring(&entry.target) {
            Ok(restored) => {
                let fallback = entry.replaced_source.clone();
                entries.remove(&id);
                Ok(restored.or(fallback))
            }
            Err(error) => {
                let message = error.to_string();
                entry.display.cleanup_pending = true;
                entry.display.last_error = Some(message.clone());
                Err(Error::CleanupPending { id, message })
            }
        }
    }

    fn require_open_session(&self, session: Uuid) -> Result<()> {
        let sessions = self.sessions.lock()
            .map_err(|_| Error::Platform("session ownership state is poisoned".into()))?;
        if sessions.get(&session).and_then(Weak::upgrade)
            .is_some_and(|closed| !closed.load(Ordering::Acquire))
        {
            Ok(())
        } else {
            Err(Error::SessionClosed)
        }
    }

    fn automatic_source(
        &self,
        entries: &mut BTreeMap<LeaseId, Entry>,
        session: Uuid,
    ) -> Result<Option<String>> {
        if let Some(entry) = entries.values().find(|entry| entry.origin == EntryOrigin::Headless) {
            return Ok((!entry.display.cleanup_pending).then(|| entry.display.source.clone()));
        }
        let id = LeaseId(Uuid::new_v4());
        let spec = Spec::default();
        let name = "Eclipse Headless";
        let Some((target, claim)) = self.backend.allocate_headless(id, name, spec)? else {
            return Ok(None);
        };
        let source = target.source.clone();
        let display = Display {
            id,
            owner: Owner::Session(session),
            spec,
            actual: target.actual,
            name: name.into(),
            source: source.clone(),
            active: target.active,
            detached: !target.active,
            persistent: false,
            enabled: true,
            restore_layout: false,
            cleanup_pending: false,
            last_error: None,
            replaced_display: None,
        };
        // Only the existing Windows device journal retains this lease for
        // crash recovery. It never becomes a saved monitor definition.
        entries.insert(id, Entry {
            _claim: claim,
            target: target.key,
            display,
            explicit_temporary: true,
            origin: EntryOrigin::Headless,
            replaced_source: None,
        });
        tracing::info!(%source, "temporary display created for headless desktop");
        Ok(Some(source))
    }

    pub(crate) fn select_session_source(
        &self,
        session: Uuid,
        allow_headless: bool,
        select: impl FnOnce(Option<&str>) -> anyhow::Result<uu_capture::CaptureSource>,
    ) -> anyhow::Result<uu_capture::CaptureSource> {
        let mut entries = self.lock()?;
        self.require_open_session(session)?;
        let automatic = if allow_headless && !self.manual_closing.load(Ordering::Acquire) {
            self.automatic_source(&mut entries, session)?
        } else {
            None
        };
        let source = select(automatic.as_deref())?;
        if let uu_capture::CaptureSource::Monitor(name) = &source {
            self.track_source_locked(&entries, session, name)?;
        }
        Ok(source)
    }

    fn track_source_locked(
        &self,
        entries: &BTreeMap<LeaseId, Entry>,
        session: Uuid,
        source: &str,
    ) -> Result<()> {
        if let Some(entry)=entries.values().find(|e|e.display.source==source) {
            self.viewers.lock().map_err(|_|Error::Platform("display viewers are poisoned".into()))?.entry(session).or_default().insert(entry.display.id);
        }
        Ok(())
    }
    pub fn release_session(&self, session_id: Uuid) -> Result<()> {
        let mut persistence_error=None;
        let mut entries = self.lock()?;
        let ids: Vec<_> = {
            // Closing and activation share the ownership lock. An in-flight
            // create either completes before this snapshot or sees closed;
            // it cannot publish a new lease after disconnect cleanup.
            if let Some(closed) = self
                .sessions
                .lock()
                .map_err(|_| Error::Platform("session ownership state is poisoned".into()))?
                .get(&session_id)
                .and_then(Weak::upgrade)
            {
                closed.store(true, Ordering::Release);
            }
            let mut viewers=self.viewers.lock().map_err(|_|Error::Platform("display viewers are poisoned".into()))?;
            let departing=viewers.remove(&session_id).unwrap_or_default();
            let still_viewed:std::collections::BTreeSet<_>=viewers.values().flat_map(|ids|ids.iter().copied()).collect();
            drop(viewers);
            let keep=self.keep_after_stream()?&&!self.manual_closing.load(Ordering::Acquire);
            let saved=if keep&&entries.values().any(|entry|entry.display.owner==Owner::Session(session_id)&&!entry.display.cleanup_pending&&!entry.explicit_temporary) {match self.save_disconnected(&entries,session_id){Ok(())=>true,Err(error)=>{persistence_error=Some(error);false}}}else{false};
            for entry in entries.values_mut().filter(|e|e.display.owner==Owner::Session(session_id)) {
                if (entry.display.persistent||still_viewed.contains(&entry.display.id)||(saved&&!entry.explicit_temporary))&&!entry.display.cleanup_pending {
                    entry.display.owner=Owner::Manual;if saved&&!entry.explicit_temporary {entry.display.persistent=true;}
                }
            }
            entries
                .iter()
                .filter_map(|(id, entry)| {
                    (entry.display.owner == Owner::Session(session_id) || (departing.contains(id)&&!still_viewed.contains(id)&&!entry.display.persistent)).then_some(*id)
                })
                .collect()
        };
        let mut first_error = persistence_error;
        for id in ids {
            // A new selection cannot attach to a display after it has been
            // deemed unused and before Windows has removed its device.
            if let Err(error) = self.remove_locked(&mut entries,id,None,false) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Called after the host has stopped accepting local management work.
    /// Failed removals remain pending and can be retried before process exit.
    pub fn release_manual(&self) -> Result<()> {
        let ids: Vec<_> = self
            .lock()?
            .iter()
            .filter_map(|(id, entry)| (entry.display.owner == Owner::Manual).then_some(*id))
            .collect();
        let mut first_error = None;
        for id in ids {
            if let Err(error) = self.remove_owned(id, Some(Owner::Manual), false) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Final process shutdown: retire queued manual creates before cleanup.
    /// This is intentionally permanent for this Manager, unlike release_manual.
    pub fn shutdown_manual(&self) -> Result<()> {
        {
            let mut _ownership = self.lock()?;
            self.manual_closing.store(true, Ordering::Release);
            for (id,entry) in _ownership.iter().filter(|(_,e)|e.display.owner==Owner::Manual) {
                self.remember_position(*id,self.backend.position(&entry.target)?)?;
            }
            // Persisted targets intentionally outlive this process. A later
            // host must reacquire the recorded target under a fresh claim.
            _ownership.retain(|_,entry|entry.display.owner!=Owner::Manual||!entry.display.persistent||entry.display.cleanup_pending);
        }
        let result = self.release_manual();
        self.backend.shutdown();
        result
    }

    pub fn session_guard(self: &Arc<Self>, session_id: Uuid) -> SessionGuard {
        let closed = match self.sessions.lock() {
            Ok(mut sessions) => {
                sessions.retain(|_, value| value.strong_count() > 0);
                if let Some(existing) = sessions.get(&session_id).and_then(Weak::upgrade) {
                    existing
                } else {
                    let closed = Arc::new(AtomicBool::new(false));
                    sessions.insert(session_id, Arc::downgrade(&closed));
                    closed
                }
            }
            Err(_) => Arc::new(AtomicBool::new(true)),
        };
        SessionGuard {
            manager: self.clone(),
            session_id,
            _closed: closed,
        }
    }
}

struct CapacityProvider<'a> {
    manager: &'a Manager,
    leases: u32,
    initial: Option<&'a str>,
    package: Option<&'a [(String, Vec<u8>)]>,
}
impl preparation::Provider for CapacityProvider<'_> {
    type Package = Vec<(String, Vec<u8>)>;
    fn observe(&self) -> preparation::Result<preparation::Observation> {
        let mut state = self
            .manager
            .backend
            .preparation_observation()
            .map_err(|error| preparation::Failure::unchanged(error.to_string()))?
            .ok_or_else(|| preparation::Failure::unchanged("driver preparation is unavailable"))?;
        state.authority &= self.manager.preparation_owner.load(Ordering::Acquire)
            || (self.package.is_some()
                && !state.driver_present
                && self.manager.fresh_install_admission().is_ok());
        state.live_install &= self.manager.preparation_owner.load(Ordering::Acquire);
        state.claimed_targets = state.claimed_targets.max(self.leases);
        state.active_streams = state
            .active_streams
            .saturating_add(self.manager.preparation_streams(self.initial));
        Ok(state)
    }
    fn download_pinned(&self) -> preparation::Result<Self::Package> {
        match self.package {
            Some(package) => Ok(package.to_vec()),
            None => self.manager.backend.download_capacity_driver(),
        }
    }
    fn host_idle(&self) -> preparation::Result<()> {
        if self.package.is_some() && !self.manager.preparation_owner.load(Ordering::Acquire) {
            self.manager.fresh_install_admission()?;
        }
        if !(self.manager.preparation_owner.load(Ordering::Acquire) || self.package.is_some())
            || !self.manager.backend.preparation_authorized()
            || self.leases != 0
            || self.manager.preparation_streams(self.initial) != 0
        {
            return Err(preparation::Failure {
                message: "host authorization or stream state changed during driver preparation"
                    .into(),
                outcome: preparation::FailureOutcome::AdmissionChanged,
            });
        }
        Ok(())
    }
    fn first_install_checkpoint(&self) -> preparation::Result<()> {
        if !self.manager.preparation_owner.load(Ordering::Acquire)
            || !self.manager.backend.preparation_authorized() || self.leases != 0
        {
            return Err(preparation::Failure {
                message:"first-install ownership or authorization changed".into(),
                outcome:preparation::FailureOutcome::AdmissionChanged,
            });
        }
        Ok(())
    }
    fn apply(
        &self,
        minimum: u32,
        package: Option<&Self::Package>,
        checkpoint: &(dyn Fn() -> preparation::Result<()> + Sync),
    ) -> preparation::Result<()> {
        self.manager
            .backend
            .prepare_capacity(minimum, package.map(Vec::as_slice), checkpoint)
    }
}

/// Host connection owner, independent of video/capture restarts. The normal
/// shutdown should explicitly release on its blocking worker before Drop.
pub struct SessionGuard {
    manager: Arc<Manager>,
    session_id: Uuid,
    _closed: Arc<AtomicBool>,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Err(error) = self.manager.release_session(self.session_id) {
            tracing::warn!(%error, "virtual display session cleanup remains pending");
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
struct Unsupported;

#[cfg(not(any(windows, target_os = "linux")))]
impl Backend for Unsupported {
    fn claim(&self, _: &TargetKey) -> Result<Box<dyn Claim>> {
        Err(Error::Unsupported)
    }
    fn is_claimed(&self, _: &TargetKey) -> Result<bool> {
        Err(Error::Unsupported)
    }
    fn inventory(&self) -> Result<Inventory> {
        Ok(Inventory {
            supported: false,
            driver_present: false,
            targets: Vec::new(),
            explanation: None,
        })
    }
    fn activate(&self, _: &TargetKey, _: Spec) -> std::result::Result<Target, ActivationFailure> {
        Err(ActivationFailure {
            message: Error::Unsupported.to_string(),
            activated: false,
        })
    }
    fn deactivate(&self, _: &TargetKey) -> Result<()> {
        Err(Error::Unsupported)
    }
    fn prepare(&self, _: &TargetKey) -> Result<()> {
        Err(Error::Unsupported)
    }
}

#[cfg(test)]
mod tests;

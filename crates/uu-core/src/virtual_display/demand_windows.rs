//! One monitor per independently hosted, signed Mtt device. No target pool is
//! published, and deleting a lease uninstalls only its recorded PnP instance.
//! All entry points run under the global display lifecycle mutex.
use super::*;
use crate::virtual_display::{capacity_config, demand_ownership::{self, Node}, install_windows as driver};
use provision::capacity::{self, store};
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    directory: Option<PathBuf>,
    records: Vec<Record>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShiftedNeighbor {
    key: TargetKey,
    original_position: Position,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplacedPhysical {
    key: TargetKey,
    source_name: String,
    friendly_name: String,
    spec: Spec,
    position: Position,
    #[serde(default)]
    refresh_num: u32,
    #[serde(default)]
    refresh_den: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shifted_neighbors: Vec<ShiftedNeighbor>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    scope: String,
    lease: Uuid,
    token: Uuid,
    instance: Option<String>,
    target: Option<TargetKey>,
    ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore_configuration: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced_physical: Option<ReplacedPhysical>,
}
impl Record {
    // Marking a published target pending for rollback must never relax proof.
    fn installed(&self) -> bool { self.ready || self.target.is_some() }

    fn instance(&self) -> Result<Option<String>> {
        match &self.instance {
            Some(instance) => Ok(Some(instance.clone())),
            None => driver::find_unbound_demand(&self.token.to_string()),
        }
    }
}
fn fail(message: impl Into<String>) -> Error {
    Error::Platform(message.into())
}
fn path() -> Result<PathBuf> {
    Ok(store::root()?.join("on-demand.json"))
}
fn load() -> Result<State> {
    let path = path()?;
    if !path.try_exists().map_err(|e| fail(e.to_string()))? {
        return Ok(State::default());
    }
    let state: State =
        serde_json::from_slice(&store::read(&path)?).map_err(|e| fail(e.to_string()))?;
    if state.records.len() > 128
        || state
            .records
            .iter()
            .any(|r| !crate::service_profile::valid_id(&r.scope))
    {
        return Err(fail("invalid virtual device ownership inventory"));
    }
    let mut tokens = HashSet::new();
    let mut identities = HashSet::new();
    for record in &state.records {
        if !tokens.insert(record.token) || !identities.insert((record.scope.as_str(), record.lease))
        {
            return Err(fail("duplicated virtual device ownership identity"));
        }
    }
    Ok(state)
}
fn save(state: &State) -> Result<()> {
    crate::private_file::write_atomic(
        &path()?,
        &serde_json::to_vec_pretty(state).map_err(|e| fail(e.to_string()))?,
    )
    .map_err(|e| fail(e.to_string()))
}
fn verify_package(directory: &Path) -> Result<()> {
    for expected in &driver_package().files {
        let bytes = store::read(&directory.join(&expected.name))?;
        if expected.name == "vdd_settings.xml" {
            let original = capacity_config::exact_count(&bytes, 1)?;
            if original.original_count != 1 {
                return Err(fail(
                    "on-demand driver configuration no longer specifies one monitor",
                ));
            }
        } else if bytes.len() != expected.bytes
            || hex::encode(Sha256::digest(&bytes)) != expected.sha256
        {
            return Err(fail(
                "prepared driver differs from the original signed package",
            ));
        }
    }
    Ok(())
}
pub(super) fn prepared() -> Result<bool> {
    let state = load()?;
    match state.directory {
        Some(directory) => {
            verify_package(&directory)?;
            Ok(driver::published_driver()?.is_some())
        }
        None => Ok(false),
    }
}
pub(super) fn recover_uninstalled_legacy() -> Result<()> {
    if capacity::recovery_pending()? {
        driver::no_existing_mtt_node().map_err(|_| {
            fail("旧版驱动操作尚未完成，关联设备已保留；请先在源机核对该操作后重试。")
        })?;
        // A proven absent adapter needs no stream interruption: the legacy
        // recovery verifies its original package and unchanged live desktop,
        // retires only the exact stale value and archives its journal.
        capacity::recover(&|| Ok(())).map_err(|error| fail(error.message))?;
    }
    Ok(())
}
pub(super) fn prepare(package: &[(String, Vec<u8>)]) -> Result<()> {
    crate::service_admin::windows::require_administrator()
        .map_err(|_| Error::AdministratorRequired)?;
    let mut state = load()?;
    if let Some(directory) = &state.directory {
        verify_package(directory)?;
        return driver::stage_signed_driver(directory).map(|_| ());
    }
    // Stage, verify and retain the signed package; publish no PnP device.
    driver::stage_demand_package(package, false, |directory| {
        state.directory = Some(directory.to_path_buf());
        save(&state)
    })
}

pub(super) fn check_reinstall(scope: &str, captures: &[(String, Option<String>)]) -> Result<()> {
    let state = load()?;
    if state.records.iter().any(|record| record.scope != scope) {
        return Err(fail(uu_i18n::text("其它 Eclipse 配置仍有虚拟显示器。请从所属配置移除后再重装驱动。")));
    }
    let mut owned = BTreeSet::new();
    for record in &state.records {
        let token = record.token.to_string();
        if let Some(instance) = record.instance()? {
            if driver::verify_demand_device(&instance, &token, record.installed())? {
                owned.insert(instance.to_ascii_lowercase());
            }
        }
    }
    let nodes = driver::demand_instances()?;
    if nodes.iter().any(|instance| !owned.contains(&instance.to_ascii_lowercase())) {
        return Err(fail(uu_i18n::text("Windows 中还有其它程序安装的 Mtt 虚拟显示器。请先在原驱动管理器中移除，再重装 Eclipse 的驱动。")));
    }
    check_reinstall_captures(captures, &nodes)
}

pub(super) fn reinstall(scope: &str, package: &[(String, Vec<u8>)]) -> Result<()> {
    check_reinstall(scope, &[])?;
    reconcile_owner(scope, &BTreeSet::new())?;
    recover_uninstalled_legacy()?;
    let mut state = load()?;
    let old = state.directory.clone();
    driver::stage_demand_package(package, true, |directory| {
        state.directory = Some(directory.to_path_buf());
        save(&state)
    })?;
    if let Some(old) = old {
        if let Err(error) = driver::remove_prepared_package(&old) {
            tracing::warn!(%error, "old owned driver staging could not be completely removed");
        }
    }
    Ok(())
}
pub(super) fn retire_idle_pool() -> Result<()> {
    let Some(directory) = driver::current_configuration()? else {
        return Ok(());
    };
    if load()?.directory.as_deref() == Some(&directory) {
        return Ok(());
    }
    if capacity::legacy_owned(&directory)?.is_empty() {
        return Ok(());
    }
    capacity::retire_legacy_pool(&directory, &BTreeSet::new())?;
    driver::retire_uninstalled_configuration(&directory)
}
fn recover_record(state: &State, record: &Record) -> Result<bool> {
    recover_record_inner(state, record, true)
}

fn recover_record_inner(state: &State, record: &Record, restore_physical: bool) -> Result<bool> {
    if restore_physical {
        if let Some(replaced) = &record.replaced_physical {
            if let Err(error) = restore_physical_display(replaced, record.target.as_ref()) {
                tracing::warn!(%error, "failed to restore replaced physical display during recovery");
            }
        }
    }
    let token = record.token.to_string();
    let removed = match record.instance()? {
        Some(instance) => driver::remove_demand_device(&instance, &token, record.installed())?,
        None => false,
    };
    if let Some(base) = &state.directory {
        let directory = base.join(format!("monitor-{}", record.token));
        // A different installer can choose our directory as its global
        // VDDPATH. Its live driver now depends on those files.
        if driver::current_configuration()?.as_ref() == Some(&directory)
            && !owns_all_instances(state, &driver::demand_instances()?)?
        {
            tracing::warn!("preserved virtual display configuration in use by an unowned adapter");
        } else {
            driver::remove_monitor_configuration(base, record.token, record.restore_configuration.as_deref())?;
        }
    }
    Ok(removed)
}
// Background reconciliation may meet an old reference to a replaced device,
// or a live claim from another process. Neither is authority to retire it.
fn recovery_keys(record: &Record) -> Result<Option<BTreeSet<TargetKey>>> {
    let mut keys: BTreeSet<_> = record.target.iter().cloned().collect();
    if let Some(instance) = record.instance()? {
        let node = driver::demand_identity(&instance)?;
        if !matches!(node, Node::Absent) {
            if !node.matches(&record.token.to_string(), record.installed()) {
                return Ok(None);
            }
            if node.matches(&record.token.to_string(), true) {
                keys.extend(targets_for_instance(&instance)?.into_iter().map(|target| target.key));
            }
        }
    }
    Ok(Some(keys))
}
fn reclaim_unheld(state: &mut State, record: &Record) -> Result<()> {
    let Some(keys) = recovery_keys(record)? else { return Ok(()); };
    let mut claims = Vec::new();
    for key in keys {
        match super::super::ownership_windows::claim(&key) {
            Ok(claim) => claims.push(claim),
            Err(Error::Claimed) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    recover_record(state, record)?;
    state.records.retain(|r| r.token != record.token);
    save(state)
}

pub(super) fn reconcile_owner(scope: &str, retained: &BTreeSet<Uuid>) -> Result<()> {
    let mut state = load()?;
    let records: Vec<_> = state
        .records
        .iter()
        .filter(|r| r.scope == scope)
        .cloned()
        .collect();
    for record in records {
        // A ready persistent device outlives the previous process. Its next
        // owner verifies the exact instance and acquires a new target claim.
        if record.ready && retained.contains(&record.lease) { continue; }
        reclaim_unheld(&mut state, &record)?;
    }
    Ok(())
}
enum Configuration {
    Private(PathBuf),
    // New independently hosted nodes inherit the external driver's advertised
    // modes. Never switch VDDPATH or write a per-monitor EDID in this mode.
    Shared(Option<PathBuf>),
}
fn shared_configuration(current: Option<PathBuf>) -> Result<Configuration> {
    use std::path::{Component, Prefix};
    // This is the signed Mtt driver's fallback when VDDPATH is absent.
    let directory = current.as_deref().unwrap_or(Path::new(r"C:\VirtualDisplayDriver"));
    if !directory.is_absolute() || !matches!(directory.components().next(),
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))) {
        return Err(fail("共用 Mtt 驱动需要本机的配置目录。"));
    }
    let bytes = store::read(&directory.join("vdd_settings.xml"))
        .map_err(|e| fail(format!("无法读取现有 Mtt 驱动的单屏配置 vdd_settings.xml：{e}")))?;
    let advertised = capacity_config::exact_count(&bytes, 1)?.original_count;
    if advertised != 1 {
        return Err(fail(format!("现有 Mtt 驱动设置为每个适配器创建 {advertised} 块屏幕；Eclipse 需要每个适配器一块。请在原驱动管理器中检查显示器数量。")));
    }
    Ok(Configuration::Shared(current))
}
fn owns_all_instances(state: &State, installed: &[String]) -> Result<bool> {
    for instance in installed {
        let receipts = state.records.iter().filter_map(|r| Some((r.instance.as_deref()?, r.token)));
        if !driver::demand_identity(instance)?.has_receipt(instance, receipts) {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Retire a proven Eclipse legacy pool, or coexist with the existing driver
/// using its unchanged configuration and a separately owned PnP instance.
fn select_configuration(
    state: &State,
    directory: &Path,
    saved: &BTreeSet<TargetKey>,
) -> Result<Configuration> {
    let current = driver::current_configuration()?;
    let installed = driver::demand_instances()?;
    let all_owned = owns_all_instances(state, &installed)?;
    if let Some(current) = current {
        // The registry path can survive an external adapter uninstall. If
        // every actual instance is ours, use the new monitor's own EDID and
        // restore that path after its independently hosted driver starts.
        if all_owned {
            return Ok(Configuration::Private(current));
        }
        if current == directory {
            return shared_configuration(Some(current));
        }
        let legacy = capacity::legacy_owned(&current)?;
        if installed.iter().any(|instance| !legacy.contains(instance)) {
            return shared_configuration(Some(current));
        }
        capacity::retire_legacy_pool(&current, saved)?;
        driver::retire_uninstalled_configuration(&current)?;
    } else if !all_owned {
        return shared_configuration(None);
    }
    driver::demand_configuration(directory)?;
    Ok(Configuration::Private(directory.to_path_buf()))
}
fn ready_target(record: &Record) -> Result<Option<Target>> {
    let instance = record.instance.as_ref().ok_or(Error::UnknownSlot)?;
    if !driver::verify_demand_device(instance, &record.token.to_string(), true)? {
        return Ok(None);
    }
    let mut targets = targets_for_instance(instance)?;
    if targets.len() > 1 {
        return Err(fail("持久虚拟显示器的目标身份不唯一，未接管或移除该设备。"));
    }
    targets.pop().map(Some).ok_or(Error::TargetPending)
}
pub(super) fn check_missing_target(scope: &str, id: LeaseId, key: &TargetKey) -> Result<()> {
    let state = load()?;
    let record = state.records.iter().find(|r| {
        r.scope == scope && r.lease == id.0 && r.ready && r.target.as_ref() == Some(key)
    }).ok_or(Error::UnknownSlot)?;
    // An absent PnP node can be recreated; a new key on the same node can be
    // adopted. If the original key just came back, keep its existing claim.
    if ready_target(record)?.is_some_and(|target| target.key == *key) {
        return Err(Error::TargetPending);
    }
    Ok(())
}
/// Adopt a completed device by its protected logical identity, never its name.
pub(super) fn adopt_ready(scope:&str,id:LeaseId)->Result<Option<(Target,Box<dyn Claim>)>> {
    let mut state=load()?;
    let Some(record)=state.records.iter().find(|r|r.scope==scope&&r.lease==id.0&&r.ready).cloned() else{return Ok(None);};
    let Some(target) = ready_target(&record)? else { return Ok(None); };
    let claim=super::super::ownership_windows::claim(&target.key)?;
    // Windows may change the adapter LUID after a reboot. The protected PnP
    // instance and token remain authoritative; publish the fresh full key.
    if record.target.as_ref()!=Some(&target.key) {
        state.records.iter_mut().find(|r|r.token==record.token).unwrap().target=Some(target.key.clone());
        save(&state)?;
    }
    Ok(Some((target,claim)))
}
pub(super) fn create_configured(scope:&str,id:LeaseId,saved:&BTreeSet<TargetKey>,name:&str,spec:Spec,position:Option<Position>,existing:&[(TargetKey,Spec)])->Result<(Target,Box<dyn Claim>)> {
    if let Some(record) = load()?.records.into_iter().find(|r| r.scope == scope && r.lease == id.0 && r.ready) {
        if ready_target(&record)?.is_some() {
            // Another process can publish between reclamation and creation.
            // Never touch an installed device's desktop path on this branch.
            return Err(Error::TargetPending);
        }
    }
    let before=snapshot()?;
    let authorized = owned_keys(scope)?;
    let existing: Vec<_> = existing.iter().filter(|(key, _)| authorized.contains(key)).cloned().collect();
    let mut desired=owned_placements(&before.scene.active,&existing)?;
    let (target,claim)=create_named(scope,id,saved,name,spec)?;
    desired.push((target.key.clone(),spec,position));
    let publish = configure_owned_set(scope, &desired, &before, None).and_then(|()| {
        let state = load()?;
        let record = state.records.iter().find(|r| r.scope == scope && r.lease == id.0 && r.ready)
            .ok_or(Error::UnknownSlot)?;
        ready_target(record)?.filter(|t| t.key == target.key && t.active).ok_or(Error::UnknownSlot)
    });
    match publish {
        Ok(active) => Ok((active, claim)),
        Err(error)=>{
            mark_pending(scope,id,&target.key)?;
            match remove_with_context(scope,&target.key,Some((&before,&desired[..desired.len()-1]))) {Ok(_)=>Err(error),Err(cleanup)=>Err(fail(format!("{error}; cleanup: {cleanup}")))}
        }
    }
}
pub(super) fn create_named(scope:&str,id:LeaseId,saved:&BTreeSet<TargetKey>,name:&str,spec:Spec)->Result<(Target,Box<dyn Claim>)> {
    crate::service_admin::windows::require_administrator()
        .map_err(|_| Error::AdministratorRequired)?;
    recover_uninstalled_legacy()?;
    let mut state = load()?;
    let pending: Vec<_> = state.records.iter()
        .filter(|r| r.scope == scope && !r.ready && r.lease != id.0)
        .cloned().collect();
    for record in pending {
        reclaim_unheld(&mut state, &record)?;
    }
    if let Some(record) = state
        .records
        .iter()
        .find(|r| r.scope == scope && r.lease == id.0)
        .cloned()
    {
        // A service crash can leave its device behind. An extant claim means
        // that another live owner still holds it and must not be interrupted.
        reclaim_unheld(&mut state, &record)?;
        if state.records.iter().any(|r| r.token == record.token) {
            if let Some(instance) = record.instance()? {
                driver::verify_demand_device(&instance, &record.token.to_string(), record.installed())?;
            }
            return Err(Error::Claimed);
        }
    }
    let directory = match &state.directory {
        Some(directory) => directory.clone(),
        None => return Err(Error::DriverMissing),
    };
    verify_package(&directory)?;
    if state.records.len() >= 128 { return Err(fail(uu_i18n::text("虚拟显示器登记数量已达上限"))); }
    let settings = select_configuration(&state, &directory, saved)?;
    let token = Uuid::new_v4();
    let physical_id = demand_ownership::scoped_id(scope, id.0);
    let restore_configuration = match &settings {
        Configuration::Private(path) if path != &directory => Some(path.clone()),
        _ => None,
    };
    state.records.push(Record {
        scope: scope.into(),
        lease: id.0,
        token,
        instance: None,
        target: None,
        ready: false,
        restore_configuration,
        replaced_physical: None,
    });
    save(&state)?;
    let result = (|| -> Result<(Target, Box<dyn Claim>)> {
        let private_override = match &settings {
            Configuration::Private(restore) => {
                let path = driver::stage_monitor_configuration(&directory, token, physical_id, name, spec)?;
                driver::switch_demand_configuration(restore, &path)?;
                Some((path, restore))
            }
            Configuration::Shared(expected) => {
                if driver::current_configuration()?.as_ref() != expected.as_ref() {
                    return Err(fail("Mtt 配置目录已更改，请重新启用显示器。"));
                }
                None
            }
        };
        let instance =
            driver::create_demand_device(&directory, &token.to_string(), physical_id, &mut |instance| {
                state
                    .records
                    .iter_mut()
                    .find(|r| r.token == token)
                    .unwrap()
                    .instance = Some(instance.into());
                save(&state)
            })?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last_observation = String::new();
        let target = loop {
            let targets = targets_for_instance(&instance);
            if let Err(error) = &targets {last_observation=error.to_string();}
            if let Ok(mut targets) = targets {
                last_observation=format!("{} matching targets",targets.len());
                if targets.len() > 1 {
                    return Err(fail("isolated driver published more than one monitor"));
                }
                if let Some(target) = targets.pop() {
                    // This newly registered device already has an exact
                    // connected monitor identity. A free legacy source slot
                    // is a topology decision, not a driver-readiness test.
                    break target;
                }
            }
            if Instant::now() >= deadline {
                #[cfg(test)] eprintln!("Driver initialization log: {}",driver::monitor_diagnostics(&directory,token));
                #[cfg(test)] {
                    let observation=scene()?;
                    eprintln!("pending adapter {:?}; targets {:?}",observation.supported_adapters,super::inventory(&observation).map(|v|v.targets));
                }
                return Err(fail(format!(
                    "新虚拟显示器未在十秒内就绪，正在清理本次设备。{}; enumeration: {last_observation}",
                    driver::demand_problem(&instance)
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let claim = super::super::ownership_windows::claim(&target.key)?;
        if !driver::verify_demand_device(&instance, &token.to_string(), true)? {
            return Err(Error::UnknownSlot);
        }
        if let Some((path, restore)) = private_override {
            driver::switch_demand_configuration(&path, restore)?;
        } else if let Configuration::Shared(expected) = &settings {
            if driver::current_configuration()?.as_ref() != expected.as_ref() {
                return Err(fail("Mtt 配置目录在启用期间已更改，本次设备将被移除。"));
            }
            shared_configuration(expected.clone())?;
        }
        driver::rename_demand_monitor(&target.key,&token.to_string(),name)?;
        let record = state.records.iter_mut().find(|r| r.token == token).unwrap();
        record.target = Some(target.key.clone());
        record.ready = true;
        record.restore_configuration = None;
        save(&state)?;
        Ok((target, claim))
    })();
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            let record = state
                .records
                .iter()
                .find(|r| r.token == token)
                .unwrap()
                .clone();
            match recover_record(&state, &record) {
                Ok(_) => {
                    state.records.retain(|r| r.token != token);
                    save(&state)?;
                    Err(error)
                }
                Err(cleanup) => Err(fail(format!(
                    "{error}; 本次设备尚未完成精确清理，已停止继续创建：{cleanup}"
                ))),
            }
        }
    }
}
fn mark_pending(scope: &str, id: LeaseId, key: &TargetKey) -> Result<()> {
    let mut state = load()?;
    let record = state.records.iter_mut().find(|r| r.scope == scope && r.lease == id.0 && r.target.as_ref() == Some(key))
        .ok_or(Error::UnknownSlot)?;
    record.ready = false;
    save(&state)
}
fn target_record<'a>(state: &'a State, scope: &str, key: &TargetKey) -> Result<Option<&'a Record>> {
    let mut candidates = state.records.iter().filter(|r| r.scope == scope && r.target.as_ref() == Some(key));
    let Some(record) = candidates.next() else { return Ok(None); };
    if candidates.next().is_some() { return Err(Error::DeviceOwnershipChanged); }
    Ok(Some(record))
}
pub(super) fn rename(scope: &str, key: &TargetKey, name: &str) -> Result<()> {
    let state = load()?;
    let record = target_record(&state, scope, key)?.ok_or(Error::UnknownSlot)?;
    driver::rename_demand_monitor(key, &record.token.to_string(), name)
}
fn find_path_index(paths: &[DISPLAYCONFIG_PATH_INFO], expected: &TargetKey) -> Option<usize> {
    paths
        .iter()
        .position(|p| target_key(p).is_ok_and(|(k, _)| k == *expected))
        .or_else(|| {
            paths.iter().position(|p| {
                target_key(p).is_ok_and(|(k, _)| k.monitor_path == expected.monitor_path)
            })
        })
}

fn set_path_source_position(topology: &mut Topology, path_index: usize, pos: Position) -> Result<()> {
    let path = topology.paths[path_index];
    let idx = source_mode_index(&path) as usize;
    let mode = topology
        .modes
        .get_mut(idx)
        .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        .ok_or(Error::UnknownSlot)?;
    mode.Anonymous.sourceMode.position = POINTL { x: pos.x, y: pos.y };
    Ok(())
}

fn append_path_at_position(
    mut proposal: Topology,
    all: &Topology,
    key: &TargetKey,
    spec: Spec,
    position: Position,
    refresh_override: Option<DISPLAYCONFIG_RATIONAL>,
) -> Result<Topology> {
    let identity = |path: &DISPLAYCONFIG_PATH_INFO| (adapter(path.sourceInfo.adapterId), path.sourceInfo.id);
    let used: BTreeSet<_> = proposal.paths.iter().map(identity).collect();
    let mut path = all
        .paths
        .iter()
        .find(|p| {
            p.targetInfo.targetAvailable != 0
                && !used.contains(&identity(p))
                && target_key(p).is_ok_and(|(candidate, _)| candidate == *key)
        })
        .or_else(|| {
            all.paths.iter().find(|p| {
                p.targetInfo.targetAvailable != 0
                    && !used.contains(&identity(p))
                    && target_key(p)
                        .is_ok_and(|(candidate, _)| candidate.monitor_path == key.monitor_path)
            })
        })
        .copied()
        .ok_or(Error::NoAvailableSlot)?;
    let mut source: DISPLAYCONFIG_MODE_INFO = unsafe { zeroed() };
    source.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    source.adapterId = path.sourceInfo.adapterId;
    source.id = path.sourceInfo.id;
    source.Anonymous.sourceMode = DISPLAYCONFIG_SOURCE_MODE {
        width: spec.width,
        height: spec.height,
        pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
        position: POINTL {
            x: position.x,
            y: position.y,
        },
    };
    let index = proposal.modes.iter().position(|m| {
        m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            && adapter(m.adapterId) == identity(&path).0
            && m.id == path.sourceInfo.id
    });
    let index = match index {
        Some(i) => {
            proposal.modes[i] = source;
            i
        }
        None => {
            let i = proposal.modes.len();
            proposal.modes.push(source);
            i
        }
    };
    set_source_mode_index(&mut path, index)?;
    path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    path.targetInfo.refreshRate = refresh_override.unwrap_or(DISPLAYCONFIG_RATIONAL {
        Numerator: spec.refresh_millihz,
        Denominator: 1000,
    });
    path.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
    path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    proposal.paths.push(path);
    Ok(proposal)
}

fn restore_physical_display(
    replaced: &ReplacedPhysical,
    retiring_virtual: Option<&TargetKey>,
) -> Result<Option<String>> {
    let fresh = scene()?;
    let already_active = find_path_index(&fresh.active.paths, &replaced.key);
    let mut base = fresh.active.clone();
    let mut removed_virtual = false;
    if let Some(virt) = retiring_virtual {
        if let Some(idx) = find_path_index(&base.paths, virt) {
            base.paths.remove(idx);
            removed_virtual = true;
        }
    }
    if let Some(existing_idx) = already_active {
        let live_source = source_name(&fresh.active.paths[existing_idx])
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| replaced.source_name.clone());
        let mut shifted_any = false;
        for shift in &replaced.shifted_neighbors {
            if let Some(idx) = find_path_index(&base.paths, &shift.key) {
                if set_path_source_position(&mut base, idx, shift.original_position).is_ok() {
                    shifted_any = true;
                }
            }
        }
        if (removed_virtual || shifted_any) && !base.paths.is_empty() {
            if let Ok(compacted) = compact_topology(base) {
                let mut submitted = false;
                if let Err(error) = apply(&compacted, &mut submitted) {
                    tracing::warn!(%error, "could not adjust topology while physical display was already active");
                }
            }
        }
        return Ok(Some(live_source));
    }

    let mut with_shifts = base.clone();
    for shift in &replaced.shifted_neighbors {
        if let Some(idx) = find_path_index(&with_shifts.paths, &shift.key) {
            let _ = set_path_source_position(&mut with_shifts, idx, shift.original_position);
        }
    }

    let exact_refresh = if replaced.refresh_den > 0 && replaced.refresh_num > 0 {
        DISPLAYCONFIG_RATIONAL {
            Numerator: replaced.refresh_num,
            Denominator: replaced.refresh_den,
        }
    } else {
        DISPLAYCONFIG_RATIONAL {
            Numerator: replaced.spec.refresh_millihz,
            Denominator: 1000,
        }
    };
    let auto_refresh = DISPLAYCONFIG_RATIONAL {
        Numerator: 0,
        Denominator: 0,
    };

    // Build fallback surviving rectangles in case another monitor moved during the session.
    let mut surviving_rects = Vec::new();
    for path in &base.paths {
        if let Some(mode) = base.modes.get(source_mode_index(path) as usize) {
            if mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                let s = unsafe { mode.Anonymous.sourceMode };
                surviving_rects.push((Position { x: s.position.x, y: s.position.y }, s.width, s.height));
            }
        }
    }
    let fallback_pos = super::super::placement::choose(replaced.spec, Some(replaced.position), &surviving_rects)
        .unwrap_or(replaced.position);

    let candidates: [(Topology, Position, DISPLAYCONFIG_RATIONAL); 3] = [
        (with_shifts.clone(), replaced.position, exact_refresh),
        (with_shifts, replaced.position, auto_refresh),
        (base.clone(), fallback_pos, auto_refresh),
    ];

    let mut applied = false;
    let mut last_error: Option<Error> = None;
    for (candidate_base, pos, rate) in candidates {
        let proposal = match append_path_at_position(
            candidate_base,
            &fresh.all,
            &replaced.key,
            replaced.spec,
            pos,
            Some(rate),
        ) {
            Ok(p) => p,
            Err(Error::NoAvailableSlot) => {
                tracing::warn!(
                    monitor = %replaced.friendly_name,
                    "replaced physical monitor is no longer connected; skipping re-enable"
                );
                if removed_virtual && !base.paths.is_empty() {
                    if let Ok(compacted) = compact_topology(base) {
                        let mut submitted = false;
                        let _ = apply(&compacted, &mut submitted);
                    }
                }
                return Ok(None);
            }
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let compacted = compact_topology(proposal)?;
        let mut submitted = false;
        match apply(&compacted, &mut submitted) {
            Ok(()) => {
                applied = true;
                break;
            }
            Err(error) if !submitted => {
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    if !applied {
        return Err(last_error.unwrap_or_else(|| fail("无法恢复原物理显示器")));
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(topology) = query(QDC_ONLY_ACTIVE_PATHS) {
            if let Some(idx) = find_path_index(&topology.paths, &replaced.key) {
                let path = &topology.paths[idx];
                let _ = set_color(path, replaced.spec.hdr);
                let live_source = source_name(path)
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| replaced.source_name.clone());
                return Ok(Some(live_source));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(replaced.source_name.clone()))
}

pub(super) fn create_replacing_physical(
    scope: &str,
    id: LeaseId,
    saved: &BTreeSet<TargetKey>,
    name: &str,
    spec: Spec,
    target_source: &str,
    _existing: &[(TargetKey, Spec)],
) -> Result<ReplacedAllocation> {
    let before = snapshot()?;
    let owned = owned_keys(scope)?;
    let mut matching_indices = Vec::new();
    for (idx, path) in before.scene.active.paths.iter().enumerate() {
        if source_name(path)
            .ok()
            .is_some_and(|src| src.eq_ignore_ascii_case(target_source))
        {
            matching_indices.push(idx);
        }
    }
    if matching_indices.is_empty() {
        return Err(fail(uu_i18n::text("未找到要替换的活动物理显示器")));
    }
    if matching_indices.len() > 1 {
        return Err(fail(uu_i18n::text("当前显示器处于复制模式，暂不支持一键替换，请先切换为扩展模式")));
    }
    let phys_index = matching_indices[0];
    let phys_path = before.scene.active.paths[phys_index];
    let (phys_key, phys_friendly) = target_key(&phys_path)?;
    if owned.contains(&phys_key)
        || before
            .scene
            .supported_adapters
            .contains_key(&phys_key.adapter)
    {
        return Err(fail(uu_i18n::text("当前画面已是虚拟显示器，无需再次替换")));
    }
    let phys_spec = actual(&phys_path, &before.scene.active.modes)?
        .ok_or_else(|| fail("无法读取当前物理显示器模式"))?;
    let phys_pos = position_of(&before.scene.active, &phys_key)?
        .ok_or_else(|| fail("无法读取当前物理显示器位置"))?;

    let phys_source_id = (
        adapter(phys_path.sourceInfo.adapterId),
        phys_path.sourceInfo.id,
    );
    let mut other_keys = Vec::new();
    let mut other_rects = Vec::new();
    for (idx, path) in before.scene.active.paths.iter().enumerate() {
        if idx == phys_index {
            continue;
        }
        let source_id = (adapter(path.sourceInfo.adapterId), path.sourceInfo.id);
        let mode = before
            .scene
            .active
            .modes
            .get(source_mode_index(path) as usize)
            .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .ok_or(Error::UnknownSlot)?;
        let src = unsafe { mode.Anonymous.sourceMode };
        let pos = Position {
            x: src.position.x,
            y: src.position.y,
        };
        if source_id == phys_source_id || pos == phys_pos {
            return Err(fail(uu_i18n::text("当前显示器处于复制模式，暂不支持一键替换，请先切换为扩展模式")));
        }
        let (other_key, _) = target_key(path)?;
        other_keys.push(other_key);
        other_rects.push((pos, src.width, src.height));
    }

    let plan = super::super::placement::plan_replacement(
        (phys_pos, phys_spec.width, phys_spec.height),
        spec,
        &other_rects,
    )?;
    let shifted_neighbors: Vec<ShiftedNeighbor> = plan
        .neighbor_shifts
        .iter()
        .map(|(other_idx, _)| ShiftedNeighbor {
            key: other_keys[*other_idx].clone(),
            original_position: other_rects[*other_idx].0,
        })
        .collect();
    let replaced_label = if !phys_friendly.trim().is_empty() {
        phys_friendly.trim().to_owned()
    } else {
        target_source.to_owned()
    };
    let replaced_physical = ReplacedPhysical {
        key: phys_key.clone(),
        source_name: target_source.to_owned(),
        friendly_name: replaced_label.clone(),
        spec: phys_spec,
        position: phys_pos,
        refresh_num: phys_path.targetInfo.refreshRate.Numerator,
        refresh_den: phys_path.targetInfo.refreshRate.Denominator,
        shifted_neighbors,
    };

    let (target, claim) = create_named(scope, id, saved, name, spec)?;
    {
        let mut state = load()?;
        let record = state
            .records
            .iter_mut()
            .find(|r| r.scope == scope && r.lease == id.0 && r.target.as_ref() == Some(&target.key))
            .ok_or(Error::UnknownSlot)?;
        record.replaced_physical = Some(replaced_physical.clone());
        save(&state)?;
    }

    let publish = (|| -> Result<Target> {
        let fresh = scene()?;
        let mut base = before.scene.active.clone();
        base.paths.remove(phys_index);
        for (other_idx, new_pos) in &plan.neighbor_shifts {
            if let Some(path_idx) = find_path_index(&base.paths, &other_keys[*other_idx]) {
                set_path_source_position(&mut base, path_idx, *new_pos)?;
            }
        }

        let mut candidates = vec![spec];
        if let Some(alt) = RefreshAlternative::nearest_integer(spec) {
            if !candidates.contains(&alt.available) {
                candidates.push(alt.available);
            }
        }
        let fallback_60 = Spec {
            refresh_millihz: 60_000,
            ..spec
        };
        if !candidates.contains(&fallback_60) {
            candidates.push(fallback_60);
        }
        if spec.hdr {
            let fallback_sdr = Spec {
                refresh_millihz: 60_000,
                hdr: false,
                ..spec
            };
            if !candidates.contains(&fallback_sdr) {
                candidates.push(fallback_sdr);
            }
        }

        let mut applied_spec = None;
        for candidate_spec in candidates {
            let proposal = append_path_at_position(
                base.clone(),
                &fresh.all,
                &target.key,
                candidate_spec,
                plan.virtual_pos,
                None,
            )?;
            let compacted = compact_topology(proposal)?;
            let mut submitted = false;
            match apply(&compacted, &mut submitted) {
                Ok(()) => {
                    applied_spec = Some(candidate_spec);
                    break;
                }
                Err(Error::InvalidDisplayConfiguration) if !submitted => {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        let applied_spec = applied_spec.ok_or_else(|| {
            fail(uu_i18n::format!(
                "Windows 无法验证替换虚拟屏的 {}×{} 显示模式",
                spec.width,
                spec.height
            ))
        })?;

        let deadline = Instant::now() + Duration::from_secs(2);
        let active_topology = loop {
            if let Ok(topology) = query(QDC_ONLY_ACTIVE_PATHS) {
                if topology
                    .paths
                    .iter()
                    .any(|p| target_key(p).is_ok_and(|(k, _)| k == target.key))
                {
                    break topology;
                }
            }
            if Instant::now() >= deadline {
                return Err(fail("替换虚拟屏未能及时激活"));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if let Some(path) = active_topology
            .paths
            .iter()
            .find(|p| target_key(p).is_ok_and(|(k, _)| k == target.key))
        {
            if let Err(error) = set_color(path, applied_spec.hdr) {
                if applied_spec.hdr {
                    tracing::warn!(%error, "could not enable HDR on replacement virtual display");
                }
            }
        }
        let settled = query(QDC_ONLY_ACTIVE_PATHS)?;
        let path = settled
            .paths
            .iter()
            .find(|p| target_key(p).is_ok_and(|(k, _)| k == target.key))
            .ok_or(Error::UnknownSlot)?;
        let source = source_name(path)?;
        if source.is_empty() {
            return Err(fail("替换虚拟屏未分配可采集显示名称"));
        }
        let observed_actual = actual(path, &settled.modes)?.or(Some(applied_spec));
        Ok(Target {
            key: target.key.clone(),
            name: name.to_owned(),
            source,
            active: true,
            available: false,
            actual: observed_actual,
        })
    })();

    match publish {
        Ok(active) => Ok(ReplacedAllocation {
            target: active,
            claim,
            replaced_label,
            replaced_source: target_source.to_owned(),
        }),
        Err(error) => {
            let _ = mark_pending(scope, id, &target.key);
            match remove_with_context(scope, &target.key, None) {
                Ok(_) => Err(error),
                Err(cleanup) => Err(fail(format!("{error}; cleanup: {cleanup}"))),
            }
        }
    }
}

pub(super) fn remove(scope: &str, key: &TargetKey) -> Result<()> {
    remove_with_context(scope, key, None).map(|_| ())
}
pub(super) fn remove_restoring(scope: &str, key: &TargetKey) -> Result<Option<String>> {
    remove_with_context(scope, key, None)
}
fn remove_with_context(scope: &str, key: &TargetKey,context:Option<(&DisplaySnapshot,&[(TargetKey,Spec,Option<Position>)])>) -> Result<Option<String>> {
    #[cfg(test)] let timer=Instant::now();
    let mut state = load()?;
    let record = target_record(&state, scope, key)?.cloned();
    let Some(record)=record else {
        // A preceding uninstall can have committed its ledger deletion before
        // a later preference-cleanup error. Absence is idempotent only after
        // freshly proving that this adapter no longer exists in CCD.
        if !scene()?.supported_adapters.contains_key(&key.adapter) {return Ok(None);}
        return Err(Error::UnknownSlot);
    };
    if let Some(replaced) = &record.replaced_physical {
        let restored = restore_physical_display(replaced, Some(key))?;
        recover_record_inner(&state, &record, false)?;
        state.records.retain(|r| r.token != record.token);
        save(&state)?;
        if state.records.is_empty() && driver::demand_instances()?.is_empty() {
            if let Some(directory) = &state.directory {
                if driver::current_configuration()?.as_ref() == Some(directory) {
                    driver::retire_uninstalled_configuration(directory)?;
                }
            }
        }
        return Ok(restored);
    }
    let before=snapshot()?;
    let survivors:Vec<_>=inventory(Some(&record.scope))?.targets.into_iter().filter(|t|t.key!=*key&&t.active).filter_map(|t|t.actual.map(|spec|(t.key,spec))).collect();
    let survivors=owned_placements(&before.scene.active,&survivors)?;
    if let Some(instance)=&record.instance {
        if driver::verify_demand_device(instance,&record.token.to_string(),record.installed())? {
            if !before.scene.supported_adapters.get(&key.adapter).is_some_and(|id| id.eq_ignore_ascii_case(instance)) {
                return Err(Error::TargetPending);
            }
            // Retire the path while Windows still knows its current topology.
            // Uninstalling a live IDD directly can replay a cached clone mode
            // for a surviving sibling even after a successful extension.
            let mut detached=before.scene.active.clone();
            // Abort if a foreign identity becomes unreadable. Leaving it out
            // of this topology would also detach that screen.
            let mut retiring = None;
            for (index, path) in detached.paths.iter().enumerate() {
                if target_key(path)?.0 == *key { retiring = Some(index); }
            }
            if let Some(index) = retiring.filter(|_| detached.paths.len() > 1) {
                detached.paths.remove(index);
                let mut submitted=false;
                if let Err(error)=apply(&detached,&mut submitted) {tracing::warn!(%error,"owned monitor detach will finish through exact device removal");}
            }
            #[cfg(test)] eprintln!("remove detached {:?}",timer.elapsed());
        }
    }
    let removed = recover_record_inner(&state, &record, false)?;
    #[cfg(test)] eprintln!("remove uninstalled {:?}",timer.elapsed());
    // Windows can select an older mode for the new connected combination.
    // Restore only this scope's surviving, exactly owned display specifications
    // from immediately before this removal; never replay a global layout.
    let (baseline,survivors)=context.unwrap_or((&before,&survivors));
    // An external uninstall has already finished. Retire its ledger and
    // configuration without resubmitting a desktop on which another capture runs.
    if removed || context.is_some() {
        configure_owned_set(scope,survivors,baseline,Some(key))?;
    }
    state.records.retain(|r| r.token != record.token);
    save(&state)?;
    if state.records.is_empty() && driver::demand_instances()?.is_empty() {
        if let Some(directory) = &state.directory {
            if driver::current_configuration()?.as_ref() == Some(directory) {
                driver::retire_uninstalled_configuration(directory)?;
            }
        }
    }
    Ok(None)
}
pub(super) fn inventory(scope: Option<&str>) -> Result<Inventory> {
    let state = load()?;
    let mut instances = BTreeSet::new();
    for record in state.records.iter().filter(|r| r.ready && Some(r.scope.as_str()) == scope) {
        if let Some(instance) = &record.instance {
            if driver::demand_identity(instance)?.matches(&record.token.to_string(), true) {
                instances.insert(instance.to_ascii_lowercase());
            }
        }
    }
    let mut targets = Vec::new();
    if !instances.is_empty() {
        let current = scene()?;
        targets = super::inventory(&current)?.targets.into_iter().filter(|target| {
            current.supported_adapters.get(&target.key.adapter).is_some_and(|instance| instances.contains(&instance.to_ascii_lowercase()))
        }).collect();
    }
    Ok(Inventory {
        supported: true,
        driver_present: state.directory.is_some() && driver::published_driver()?.is_some(),
        targets,
        explanation: None,
    })
}
pub(super) fn owned_keys(scope: &str) -> Result<BTreeSet<TargetKey>> {
    Ok(inventory(Some(scope))?.targets.into_iter().map(|target| target.key).collect())
}

#[cfg(test)]
#[path = "demand_windows_authority_probe.rs"]
mod authority_probe;

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn shared_configuration_accepts_only_one_monitor_and_preserves_external_files() {
        let directory = std::env::temp_dir().join(format!("eclipse-shared-mtt-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let settings = directory.join("vdd_settings.xml");
        let user_edid = directory.join("user_edid.bin");
        let external_edid = [0x00, 0xff, 0x12, 0x34];
        std::fs::write(&user_edid, external_edid).unwrap();

        for (counts, accepted) in [
            ("<!-- <count>8</count> --><count> 01 </count>", true),
            ("<count>16</count>", false),
            ("<count>0</count>", false),
            ("<count>one</count>", false),
            ("<count>1</count><count>1</count>", false),
        ] {
            let xml = format!(
                "\u{feff}<vdd_settings>\r\n<monitors>{counts}</monitors>\r\n</vdd_settings>"
            );
            std::fs::write(&settings, xml.as_bytes()).unwrap();
            let result = shared_configuration(Some(directory.clone()));
            if accepted {
                assert!(matches!(result, Ok(Configuration::Shared(Some(path))) if path == directory));
            } else {
                assert!(result.is_err(), "{counts}");
            }
            assert_eq!(std::fs::read(&settings).unwrap(), xml.as_bytes());
            assert_eq!(std::fs::read(&user_edid).unwrap(), external_edid);
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    #[ignore = "explicit administrator fixture; creates and removes only its own devices"]
    fn signed_driver_hotplug_preserves_sibling_and_original_displays() {
        let package = std::env::var_os("ECLIPSE_VDD_TEST_PACKAGE")
            .expect("explicit isolated driver package required");
        let package = read_pinned_package(Path::new(&package)).unwrap();
        worker(move|| {
            crate::service_admin::windows::require_administrator().unwrap();
            let original_instances=driver::demand_instances().unwrap();
            let initial=load().unwrap();
            let original_records=serde_json::to_value(&initial.records).unwrap();
            let initial_file=std::fs::read(path().unwrap()).ok();
            let previous_configuration=driver::current_configuration().unwrap();
            let original=active_signature().unwrap();assert!(!original.is_empty());
            let scope=hex::encode(Sha256::digest(Uuid::new_v4().as_bytes()));
            let result=(|| -> Result<()> {
                let timer=Instant::now();
                prepare(&package)?;
                eprintln!("prepared {:?}",timer.elapsed());
                if driver::demand_instances()?!=original_instances {return Err(fail("preparation published an unexpected device"));}
                let spec=Spec{width:1920,height:1080,refresh_millihz:60000,hdr:false};
                let first_id=LeaseId(Uuid::new_v4());
                let (first,first_claim)=create_configured(&scope,first_id,&BTreeSet::new(),"Athena Luna",spec,None,&[])?;
                eprintln!("first allocated {:?}",timer.elapsed());
                if first.name!="Athena Luna" {return Err(fail(format!("per-display EDID name was not published: {}",first.name)));}
                eprintln!("first configured {:?}",timer.elapsed());
                if driver::demand_instances()?.len()!=original_instances.len()+1 {return Err(fail("first create did not publish exactly one adapter"));}
                let (second,second_claim)=create_configured(&scope,LeaseId(Uuid::new_v4()),&BTreeSet::new(),"Apollo Sirius",spec,None,&[(first.key.clone(),spec)])?;
                eprintln!("second allocated {:?}",timer.elapsed());
                if second.name!="Apollo Sirius" {return Err(fail(format!("second EDID identity was not published: {}",second.name)));}
                eprintln!("second configured {:?}",timer.elapsed());
                if !inventory(Some(&scope))?.targets.iter().any(|t|t.key==first.key&&t.active) {return Err(fail("creating the second device deactivated the first"));}
                if driver::demand_instances()?.len()!=original_instances.len()+2 {return Err(fail("second create did not publish exactly two adapters"));}
                // Reproduce a Windows virtual clone using only our two test
                // outputs. User displays retain their full current modes.
                let mut topology=query(QDC_ONLY_ACTIVE_PATHS)?;
                let first_path=*topology.paths.iter().find(|p|target_key(p).is_ok_and(|(k,_)|k==first.key)).ok_or(Error::UnknownSlot)?;
                let second_index=topology.paths.iter().position(|p|target_key(p).is_ok_and(|(k,_)|k==second.key)).ok_or(Error::UnknownSlot)?;
                let second_path=topology.paths[second_index];
                if first_path.flags&DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE==0 || second_path.flags&DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE==0 {return Err(fail("fixture requires Windows virtual-clone support"));}
                let first_source=unsafe{topology.modes[source_mode_index(&first_path) as usize].Anonymous.sourceMode};
                let mut second_source=unsafe{topology.modes[source_mode_index(&second_path) as usize].Anonymous.sourceMode};
                if second_source.position.x!=first_source.position.x+spec.width as i32 || second_source.position.y!=0 {return Err(fail("a new display did not extend to the desktop right edge"));}
                second_source.position=first_source.position;
                topology.modes[source_mode_index(&second_path) as usize].Anonymous.sourceMode=second_source;
                topology.paths[second_index].targetInfo.Anonymous.modeInfoIdx=DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
                let mut submitted=false;apply(&topology,&mut submitted)?;
                let cloned=query(QDC_ONLY_ACTIVE_PATHS)?;
                let clone=cloned.paths.iter().find(|p|target_key(p).is_ok_and(|(k,_)|k==second.key)).ok_or(Error::UnknownSlot)?;
                let clone_source=unsafe{cloned.modes[source_mode_index(clone) as usize].Anonymous.sourceMode};
                if clone_source.position.x!=first_source.position.x || clone_source.position.y!=first_source.position.y {return Err(fail("fixture did not enter the reported clone state"));}
                configure_owned_mode(&scope,&second.key,spec,true).map_err(|e|fail(e.message))?;
                eprintln!("clone extended {:?}",timer.elapsed());
                let extended=query(QDC_ONLY_ACTIVE_PATHS)?;
                let path=extended.paths.iter().find(|p|target_key(p).is_ok_and(|(k,_)|k==second.key)).ok_or(Error::UnknownSlot)?;
                let source=unsafe{extended.modes[source_mode_index(path) as usize].Anonymous.sourceMode};
                if source.position.x!=first_source.position.x+spec.width as i32 || source.position.y!=0 {return Err(fail("virtual clone was not split and saved at the right edge"));}
                eprintln!("removing first {:?}",timer.elapsed());
                let removing=Instant::now();
                remove(&scope,&first.key)?;drop(first_claim);remove(&scope,&first.key)?;
                eprintln!("first removed {:?}",timer.elapsed());
                if removing.elapsed()>=Duration::from_secs(10) {return Err(fail("owned removal waited for the driver stop timeout"));}
                let settled=Instant::now()+Duration::from_secs(5);
                loop {
                    let remaining=inventory(Some(&scope))?;
                    if remaining.targets.len()==1 && remaining.targets[0].key==second.key && remaining.targets[0].active
                        && remaining.targets[0].actual.is_some_and(|s|s.width==spec.width&&s.height==spec.height&&s.refresh_millihz.abs_diff(spec.refresh_millihz)<=1&&s.hdr==spec.hdr) {break;}
                    if Instant::now()>=settled {return Err(fail(format!("removing one device interrupted its sibling: expected {:?}, observed {:?}",second.key,remaining.targets)));}
                    std::thread::sleep(Duration::from_millis(100));
                }
                remove(&scope,&second.key)?;drop(second_claim);
                eprintln!("second removed {:?}",timer.elapsed());
                // Re-enable the same logical identity above the primary, then
                // add two siblings and remove in the opposite order.
                let above=Position{x:0,y:-(spec.height as i32)};
                let (restored,restored_claim)=create_configured(&scope,first_id,&BTreeSet::new(),"Athena Luna",spec,Some(above),&[])?;
                if position_of(&query(QDC_ONLY_ACTIVE_PATHS)?,&restored.key)?!=Some(above) {return Err(fail("saved position above primary was not restored"));}
                let expected=format!("root\\display\\{}",demand_ownership::scoped_id(&scope, first_id.0).simple());
                if load()?.records.iter().find(|r|r.lease==first_id.0).and_then(|r|r.instance.as_ref())!=Some(&expected) {return Err(fail("re-enable did not keep its logical PnP identity"));}
                rename(&scope,&restored.key,"办公副屏 Atlas")?;
                let sibling_spec=Spec{width:1920,height:1200,refresh_millihz:59_940,hdr:false};
                let (sibling,sibling_claim)=create_configured(&scope,LeaseId(Uuid::new_v4()),&BTreeSet::new(),"Artemis Vega",sibling_spec,None,&[(restored.key.clone(),spec)])?;
                if position_of(&query(QDC_ONLY_ACTIVE_PATHS)?,&restored.key)?!=Some(above) {return Err(fail("new sibling moved the screen above primary"));}
                let before=snapshot()?;
                let existing=[(restored.key.clone(),spec),(sibling.key.clone(),sibling_spec)];
                let mut desired=owned_placements(&before.scene.active,&existing)?;
                let third_spec=Spec{width:1280,height:720,..spec};
                let (third,third_claim)=create_named(&scope,LeaseId(Uuid::new_v4()),&BTreeSet::new(),"Zeus Orion",third_spec)?;
                // Simulate Windows disabling an existing sibling during PnP.
                deactivate(&restored.key,&owned_keys(&scope)?)?;
                desired.push((third.key.clone(),third_spec,None));
                configure_owned_set(&scope,&desired,&before,None)?;
                if position_of(&query(QDC_ONLY_ACTIVE_PATHS)?,&restored.key)?!=Some(above) {return Err(fail("hotplug did not reconnect the previously enabled screen"));}
                if inventory(Some(&scope))?.targets.iter().filter(|t|t.active).count()!=3 {return Err(fail("third display left an enabled sibling disconnected"));}
                remove(&scope,&third.key)?;drop(third_claim);
                remove(&scope,&sibling.key)?;drop(sibling_claim);
                // Detaching from the desktop leaves the owned PnP device
                // enabled. Reclaiming it must not undo that Windows choice.
                deactivate(&restored.key,&owned_keys(&scope)?)?;
                drop(restored_claim);
                let detached_layout=active_signature()?;
                let (detached,claim)=adopt_ready(&scope,first_id)?.ok_or(Error::UnknownSlot)?;
                if detached.key!=restored.key || detached.active || detached.actual.is_some() || active_signature()?!=detached_layout {
                    return Err(fail("reclaim changed a device detached by Windows"));
                }
                remove(&scope,&detached.key)?;drop(claim);
                let (right,right_claim)=create_configured(&scope,first_id,&BTreeSet::new(),"Athena Luna",spec,None,&[])?;
                if position_of(&query(QDC_ONLY_ACTIVE_PATHS)?,&right.key)?.is_none_or(|p|p.y!=0||p.x<=0) {return Err(fail("restore off did not extend to primary right"));}
                remove(&scope,&right.key)?;drop(right_claim);
                eprintln!("identity, both removal orders, saved position, restore off and third screen verified {:?}",timer.elapsed());
                if driver::demand_instances()?!=original_instances {return Err(fail("deleted devices left disconnected adapter nodes"));}
                let deadline=Instant::now()+Duration::from_secs(10);
                loop {
                    if active_signature()?==original {break;}
                    if Instant::now()>=deadline {return Err(fail("original physical/external display layout did not remain intact"));}
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(())
            })();
            // Clean exact resources even when an assertion above fails. Never
            // restore a desktop snapshot or remove unrelated adapters.
            let cleanup=reconcile_owner(&scope,&BTreeSet::new());
            let final_state=load().unwrap();
            if cleanup.is_ok() && final_state.records.is_empty() && driver::demand_instances().unwrap().is_empty() {
                if let Some(directory)=&final_state.directory {
                    if driver::current_configuration().unwrap().as_deref()==Some(directory) {driver::retire_uninstalled_configuration(directory).unwrap();}
                }
                if let Some(directory)=previous_configuration {driver::demand_configuration(&directory).unwrap();}
                match initial_file {
                    Some(bytes)=>crate::private_file::write_atomic(&path().unwrap(),&bytes).unwrap(),
                    None=>{if path().unwrap().exists(){std::fs::remove_file(path().unwrap()).unwrap();}},
                }
                if initial.directory.is_none() {
                    if let Some(directory)=&final_state.directory {
                        for file in &driver_package().files {std::fs::remove_file(directory.join(&file.name)).unwrap();}
                        std::fs::remove_dir(directory).unwrap();
                    }
                }
            }
            assert!(cleanup.is_ok(),"fixture cleanup pending: {cleanup:?}");
            assert_eq!(serde_json::to_value(&load().unwrap().records).unwrap(),original_records,"fixture changed an existing display owner");
            assert!(result.is_ok(),"signed driver lifecycle failed: {result:?}");
        }).unwrap();
        // Exercise the public owner command path and manager state against the
        // signed driver too, outside the lifecycle lock acquired by each call.
        let original=worker(||Ok::<_,Error>((active_signature()?,serde_json::to_value(load()?.records).map_err(|e|fail(e.to_string()))?))).unwrap().unwrap();
        let directory=std::env::temp_dir().join(format!("eclipse-display-definitions-{}",Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let manager=Manager::shared();manager.configure_saved_displays(&directory).unwrap();
        use crate::native_virtual_display::{execute_local_owner,Request,Response};
        let command=|request:Request|execute_local_owner(request.into()).map_err(|e|fail(e.to_string()));
        let result=(||->Result<()> {
            let Response::Created{display}=command(Request::Add)? else{return Err(fail("definition command returned no record"));};
            if display.active||display.enabled {return Err(fail("adding a definition published a device"));}
            let spec=Spec{width:1920,height:1200,refresh_millihz:59_940,hdr:false};
            command(Request::Configure{id:display.id,name:"Athena Luna".into(),spec})?;
            command(Request::SetEnabled{id:display.id,enabled:true})?;
            command(Request::SetPersistent{id:display.id,persistent:false})?;
            let active=manager.list()?.remove(0);
            if !active.active||active.actual!=Some(spec) {return Err(fail("public enable did not connect the configured mode"));}
            let a=Uuid::new_v4();let b=Uuid::new_v4();let guard_a=manager.session_guard(a);let guard_b=manager.session_guard(b);
            for viewer in [a, b] {
                manager.select_session_source(viewer, false, |_| Ok(uu_capture::CaptureSource::Monitor(active.source.clone())))
                    .map_err(|error| fail(error.to_string()))?;
            }
            manager.release_session(a)?;drop(guard_a);
            if !manager.list()?[0].active {return Err(fail("temporary screen was disabled while another viewer used it"));}
            manager.release_session(b)?;drop(guard_b);
            let disabled=manager.list()?.remove(0);
            if disabled.enabled||disabled.active||disabled.id!=display.id {return Err(fail("last disconnect failed to retain a disabled definition"));}
            let owner=Uuid::new_v4();let guard=manager.session_guard(owner);
            let reused=manager.create_for_session(owner,spec,false,None)?;
            if reused.id!=display.id {return Err(fail("temporary reconnection created another definition"));}
            manager.release_session(owner)?;drop(guard);
            command(Request::Remove{id:display.id})?;
            if !manager.list()?.is_empty() {return Err(fail("deleting the disabled definition left a record"));}
            eprintln!("public Add/configure/enable, final-viewer disable and temporary reuse verified");
            Ok(())
        })();
        let cleanup=manager.close_all();let shutdown=manager.shutdown_manual();
        assert!(cleanup.is_ok()&&shutdown.is_ok(),"definition fixture cleanup pending: {cleanup:?}, {shutdown:?}");
        let observed=worker(||Ok::<_,Error>((active_signature()?,serde_json::to_value(load()?.records).map_err(|e|fail(e.to_string()))?))).unwrap().unwrap();
        assert_eq!(observed,original,"manager fixture changed an existing display or owner");
        std::fs::remove_dir_all(directory).unwrap();
        assert!(result.is_ok(),"public definition lifecycle failed: {result:?}");
    }
}

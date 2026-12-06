//! Shared client presets belong to the controller profile, not the host.
use super::{valid_id, Book, Profile, Store, TrustStore};
use crate::{client_settings::{ClientSettings, NamedClientSettings}, config_file, private_file};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

const FILE: &str = "client-presets.yaml";
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClientPresetChoice {
    Default,
    Global(String),
    Device(String),
}

/// Only shared definitions and their selections are stored here. Leave the
/// strict host/legacy device book unchanged, including the device's previous
/// choice to fall back to when a shared preset is deleted or on downgrade.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedClientPresets {
    version: u32,
    #[serde(default)]
    configs: Vec<NamedClientSettings>,
    #[serde(default)]
    selected: BTreeMap<String, String>,
}

impl Default for SharedClientPresets {
    fn default() -> Self { Self { version: 1, configs: Vec::new(), selected: BTreeMap::new() } }
}

impl SharedClientPresets {
    pub fn configs(&self) -> &[NamedClientSettings] { &self.configs }

    pub fn choice(&self, profile: &Profile) -> ClientPresetChoice {
        if let Some(id) = self.selected.get(&profile.id) { ClientPresetChoice::Global(id.clone()) }
        else if let Some(id) = &profile.selected_client { ClientPresetChoice::Device(id.clone()) }
        else { ClientPresetChoice::Default }
    }

    pub fn get(&self, id: &str) -> Option<&NamedClientSettings> {
        self.configs.iter().find(|config| config.id == id)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "{}", uu_i18n::text("不支持此版本的全局串流配置"));
        let mut ids = HashSet::new();
        for config in &self.configs {
            config.validate()?;
            ensure!(ids.insert(&config.id), "{}", uu_i18n::text("客户端配置标识重复"));
        }
        for (device, selected) in &self.selected {
            valid_id(device)?;
            ensure!(ids.contains(selected), "{}", uu_i18n::text("请选择有效的客户端配置"));
        }
        Ok(())
    }

    fn reconcile_devices(&mut self, book: &Book) {
        for (id, choice) in std::mem::take(&mut self.selected) {
            if let Ok(profile) = book.device(&id) {
                // An exact canonical choice wins over inherited aliases.
                if profile.id == id { self.selected.insert(id, choice); }
                else { self.selected.entry(profile.id.clone()).or_insert(choice); }
            }
        }
    }
}

impl Store {
    /// Snapshot both scopes under the same lock. A damaged client-only file
    /// does not make the host/device book unavailable to the launcher.
    pub fn read_client_catalogue(&self) -> Result<(Book, Result<SharedClientPresets>)> {
        let _lock = TrustStore::lock_at(&self.directory)?;
        let book = self.read()?;
        let presets = self.load_client_presets(&book);
        Ok((book, presets))
    }

    fn load_client_presets(&self, book: &Book) -> Result<SharedClientPresets> {
        let path = self.directory.join(FILE);
        let mut presets = config_file::read_private_with(&path, MAX_BYTES, |format, bytes| {
            let presets: SharedClientPresets = format.decode(bytes)?;
            presets.validate()?;
            Ok(presets)
        }).context(uu_i18n::text("全局串流配置无法读取，原文件已保留。"))?.unwrap_or_default();
        presets.reconcile_devices(book);
        Ok(presets)
    }

    fn write_client_presets(&self, presets: &SharedClientPresets) -> Result<()> {
        presets.validate()?;
        let bytes = config_file::encode(presets)?;
        ensure!(bytes.len() <= MAX_BYTES, "{}", uu_i18n::text("全局串流配置超过 1 MiB"));
        private_file::write_atomic(&self.directory.join(FILE), &bytes)
            .context(uu_i18n::text("无法保存全局串流配置"))
    }

    fn edit_client_presets<T>(&self, edit: impl FnOnce(&Book, &mut SharedClientPresets) -> Result<T>) -> Result<T> {
        let _lock = TrustStore::lock_at(&self.directory)?;
        let book = self.read()?;
        let mut presets = self.load_client_presets(&book)?;
        let result = edit(&book, &mut presets)?;
        self.write_client_presets(&presets)?;
        Ok(result)
    }

    pub fn save_global_client_preset(&self, editing: Option<&str>, name: &str, settings: ClientSettings) -> Result<String> {
        self.edit_client_presets(|_, presets| save_named(&mut presets.configs, editing, name, settings))
    }

    pub fn remove_global_client_preset(&self, id: &str) -> Result<()> {
        self.edit_client_presets(|_, presets| {
            presets.configs.retain(|config| config.id != id);
            presets.selected.retain(|_, selected| selected != id);
            Ok(())
        })
    }

    pub fn select_client_preset(&self, device: &str, choice: ClientPresetChoice) -> Result<()> {
        match choice {
            ClientPresetChoice::Global(id) => self.edit_client_presets(|book, presets| {
                ensure!(presets.get(&id).is_some(), "{}", uu_i18n::text("请选择有效的客户端配置"));
                presets.selected.insert(book.device(device)?.id.clone(), id);
                Ok(())
            }),
            choice => self.edit_local_client_selection(device, |profile, _| {
                profile.selected_client = match choice {
                    ClientPresetChoice::Device(id) => Some(id),
                    _ => None,
                };
                Ok(())
            }),
        }
    }

    /// A stream window's “save to device” action must not change any global
    /// preset. If shared/default was selected, save a device-only preset.
    pub fn save_stream_client_settings(&self, device: &str, settings: ClientSettings) -> Result<()> {
        self.edit_local_client_selection(device, |profile, current| {
            if let ClientPresetChoice::Device(id) = current {
                let config = profile.client_configs.iter_mut().find(|config| config.id == id)
                    .context(uu_i18n::text("请选择有效的客户端配置"))?;
                config.settings = settings;
            } else {
                let config = NamedClientSettings::new(uu_i18n::text("串流设置"), settings);
                profile.selected_client = Some(config.id.clone());
                profile.client_configs.push(config);
            }
            Ok(())
        })
    }

    pub(super) fn edit_local_client_selection<T>(&self, device: &str,
        edit: impl FnOnce(&mut Profile, ClientPresetChoice) -> Result<T>) -> Result<T> {
        let _lock = TrustStore::lock_at(&self.directory)?;
        let book = self.read()?;
        let profile = book.device(device)?;
        let canonical = profile.id.clone();
        let mut presets = self.load_client_presets(&book)?;
        let choice = presets.choice(profile);
        let mut result = None;
        self.edit_locked(book, |book| {
            let profile = book.devices.iter_mut().find(|profile| profile.id == canonical).unwrap();
            result = Some(edit(profile, choice)?);
            Ok(())
        })?;
        // Commit the legacy device selection before retiring its override.
        // If this write fails, the old shared selection is still effective.
        if presets.selected.remove(&canonical).is_some() { self.write_client_presets(&presets)?; }
        Ok(result.unwrap())
    }
}

pub(super) fn save_named(configs: &mut Vec<NamedClientSettings>, editing: Option<&str>,
    name: &str, settings: ClientSettings) -> Result<String> {
    let mut value = NamedClientSettings::new(name.trim(), settings);
    if let Some(id) = editing { value.id = id.into(); }
    value.validate()?;
    let saved_id = value.id.clone();
    if let Some(id) = editing {
        let message = uu_i18n::text("配置已更改或删除，请重新选择后编辑。");
        let existing = configs.iter_mut().find(|config| config.id == id).context(message)?;
        ensure!(existing.name.trim() == value.name, "{message}");
        // Old spellings and same-named entries still belong to their IDs.
        value.name = existing.name.clone();
        *existing = value;
    } else {
        ensure!(!configs.iter().any(|config| config.name.trim() == value.name), "{}",
            uu_i18n::text("已存在同名配置，请从列表选择后编辑。"));
        configs.push(value);
    }
    Ok(saved_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_book::{Destination, LaunchConfig};

    fn fps(fps: u32) -> ClientSettings { ClientSettings { fps, ..Default::default() } }

    fn device(store: &Store, name: &str, port: u16) -> String {
        let profile = Profile::new(name, Destination::Ip { address: format!("192.0.2.10:{port}"), legacy_device: None });
        let id = profile.id.clone();
        store.save_device(profile).unwrap();
        id
    }

    #[test]
    fn shared_client_presets_are_live_references_for_each_device_but_launches_are_frozen() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let a = device(&store, "Alpha", 48998);
        let b = device(&store, "Beta", 48999);
        let own = store.save_named_client_config(&a, None, "Travel", fps(45)).unwrap();
        let original = std::fs::read(root.path().join("connections.yaml")).unwrap();
        let shared = store.save_global_client_preset(None, "Travel", fps(60)).unwrap();
        assert_eq!(store.launch(&a).unwrap().client.unwrap().fps, 45);
        assert!(store.launch(&b).unwrap().client.is_none());
        for id in [&a, &b] { store.select_client_preset(id, ClientPresetChoice::Global(shared.clone())).unwrap(); }
        assert_eq!(std::fs::read(root.path().join("connections.yaml")).unwrap(), original);

        let reopened = Store::open(root.path()).unwrap();
        let frozen = reopened.launch(&a).unwrap();
        assert_eq!(frozen.client.as_ref().unwrap().fps, 60);
        assert_eq!(reopened.launch_with_config(&a, &LaunchConfig::Named(own.clone())).unwrap().client.unwrap().fps, 45);
        assert!(reopened.launch_with_config(&b, &LaunchConfig::Named(own)).is_err());
        assert!(reopened.launch_with_config(&b, &LaunchConfig::Named(shared.clone())).is_err());
        reopened.save_global_client_preset(Some(&shared), "Travel", fps(120)).unwrap();
        assert_eq!(reopened.launch(&a).unwrap().client.unwrap().fps, 120);
        assert_eq!(reopened.launch(&b).unwrap().client.unwrap().fps, 120);
        assert_eq!(frozen.client.unwrap().fps, 60);
    }

    #[test]
    fn removing_shared_client_presets_restores_legacy_device_choices() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let a = device(&store, "Alpha", 48998);
        let b = device(&store, "Beta", 48999);
        store.save_named_client_config(&a, None, "Private", fps(45)).unwrap();
        let shared = store.save_global_client_preset(None, "Shared", fps(60)).unwrap();
        for id in [&a, &b] { store.select_client_preset(id, ClientPresetChoice::Global(shared.clone())).unwrap(); }
        store.remove_global_client_preset(&shared).unwrap();
        assert_eq!(store.launch(&a).unwrap().client.unwrap().fps, 45);
        assert!(store.launch(&b).unwrap().client.is_none());
        assert!(store.select_client_preset(&a, ClientPresetChoice::Global(shared)).is_err());
    }

    #[test]
    fn saving_stream_settings_creates_a_device_preset_without_editing_shared_client_presets() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let a = device(&store, "Alpha", 48998);
        let b = device(&store, "Beta", 48999);
        let shared = store.save_global_client_preset(None, "Shared", fps(60)).unwrap();
        for id in [&a, &b] { store.select_client_preset(id, ClientPresetChoice::Global(shared.clone())).unwrap(); }
        store.save_stream_client_settings(&a, fps(120)).unwrap();
        assert_eq!(store.launch(&a).unwrap().client.unwrap().fps, 120);
        assert_eq!(store.launch(&b).unwrap().client.unwrap().fps, 60);
        store.select_client_preset(&a, ClientPresetChoice::Default).unwrap();
        assert!(store.launch(&a).unwrap().client.is_none());
        assert_eq!(store.read().unwrap().device(&a).unwrap().client_configs.len(), 1);
    }

    #[test]
    fn damaged_shared_client_presets_do_not_change_the_device_book_or_explicit_local_launch() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let a = device(&store, "Alpha", 48998);
        let own = store.save_named_client_config(&a, None, "Private", fps(45)).unwrap();
        let broken = b"version: 900\nconfigs: []\n";
        private_file::write_atomic(&root.path().join(FILE), broken).unwrap();
        let (book, shared) = store.read_client_catalogue().unwrap();
        assert_eq!(book.device(&a).unwrap().name, "Alpha");
        assert!(shared.is_err());
        assert!(store.launch(&a).is_err());
        assert_eq!(store.launch_with_config(&a, &LaunchConfig::Named(own)).unwrap().client.unwrap().fps, 45);
        assert!(store.save_global_client_preset(None, "New", fps(60)).is_err());
        assert_eq!(std::fs::read(root.path().join(FILE)).unwrap(), broken);
    }
}

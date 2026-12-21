//! Copy legacy user data once, publish it atomically, and retain the original
//! for older releases. An incomplete copy never becomes a new device identity.
use std::{collections::BTreeMap, fs, io::{self, Read}, path::{Path, PathBuf}};
use sha2::{Digest, Sha256};

const MAX_FILES: usize = 8192;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;

pub(crate) fn snapshot(root: &Path) -> io::Result<BTreeMap<PathBuf, [u8; 32]>> {
    snapshot_with_cache(root, false, None)
}

fn snapshot_with_cache(root: &Path, include_cache: bool, excluded_subtree: Option<&Path>) -> io::Result<BTreeMap<PathBuf, [u8; 32]>> {
    fn read_error(path: &Path, cause: io::Error) -> io::Error {
        io::Error::new(cause.kind(), format!("读取配置快照失败（{}）：{cause}", path.display()))
    }
    for ancestor in root.ancestors() {
        let metadata = fs::symlink_metadata(ancestor).map_err(|e| read_error(ancestor, e))?;
        if metadata.file_type().is_symlink() { return Err(io::Error::other("configuration path contains a symbolic link")); }
        #[cfg(windows)] {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 { return Err(io::Error::other("configuration path contains a reparse point")); }
        }
    }
    fn walk(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, [u8; 32]>, total: &mut u64, include_cache: bool, excluded_subtree: Option<&Path>) -> io::Result<()> {
        for entry in fs::read_dir(directory).map_err(|e| read_error(directory, e))? {
            let entry = entry.map_err(|e| read_error(directory, e))?;
            let path = entry.path();
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            if Some(relative) == excluded_subtree { continue; }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Cache and IPC/lock state have process ownership, not profile ownership.
            if (!include_cache && relative == Path::new("cache")) || relative == Path::new(".eclipse-snapshot.json") || name.ends_with(".lock")
                || relative == Path::new("tailscale/endpoint.json")
                || (relative.components().count() == 1 && (name.starts_with("native-stream-workspace-") || name.starts_with("stream-workspace-v3-")))
                || (relative.parent() == Some(Path::new("device-trust")) && name.starts_with("launch-") && name.ends_with(".json")) { continue; }
            let metadata = fs::symlink_metadata(&path).map_err(|e| read_error(&path, e))?;
            if metadata.file_type().is_symlink() {
                return Err(io::Error::other("legacy configuration contains a symbolic link; original data was preserved"));
            }
            #[cfg(windows)]
            { use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 { return Err(io::Error::other("legacy configuration contains a reparse point")); }
            }
            if metadata.is_dir() { walk(root, &path, files, total, include_cache, excluded_subtree)?; }
            else if metadata.is_file() {
                *total = total.saturating_add(metadata.len());
                if files.len() >= MAX_FILES || *total > MAX_BYTES { return Err(io::Error::other("legacy configuration exceeds migration limits")); }
                let mut file = fs::File::open(&path).map_err(|e| read_error(&path, e))?;
                let mut digest = Sha256::new();
                let mut buffer = [0u8; 16 * 1024];
                let mut read = 0u64;
                loop {
                    let length = file.read(&mut buffer).map_err(|e| read_error(&path, e))?;
                    if length == 0 { break; }
                    read += length as u64;
                    if read > metadata.len() { return Err(io::Error::other("legacy configuration changed while reading")); }
                    digest.update(&buffer[..length]);
                }
                files.insert(relative.to_path_buf(), digest.finalize().into());
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files, &mut 0, include_cache, excluded_subtree)?;
    Ok(files)
}

pub(crate) fn profile_lease(data: &Path, exclusive: bool) -> io::Result<fs::File> {
    fs::create_dir_all(data)?;
    let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(data.join(".eclipse-profile-use.lock"))?;
    if exclusive {
        fs2::FileExt::try_lock_exclusive(&file).map_err(|e|io::Error::new(e.kind(),
            format!("当前配置仍有其它 Eclipse 窗口或命令运行，请退出后再迁移：{e}")))?;
    } else {
        fs2::FileExt::try_lock_shared(&file).map_err(|e|io::Error::new(e.kind(),
            format!("当前配置正在迁移，请等待迁移完成后重新打开：{e}")))?;
    }
    Ok(file)
}

pub(crate) fn process_lease(data: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(data.join(format!(".eclipse-process-{}.lock", std::process::id())))?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

pub(crate) fn no_other_processes(data: &Path) -> anyhow::Result<()> {
    if !data.try_exists()? { return Ok(()); }
    let own = format!(".eclipse-process-{}.lock", std::process::id());
    for entry in fs::read_dir(data)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == own || !name.starts_with(".eclipse-process-") || !name.ends_with(".lock") { continue; }
        anyhow::ensure!(entry.file_type()?.is_file(), "配置进程标记不是普通文件");
        let file = fs::OpenOptions::new().read(true).write(true).open(entry.path())?;
        anyhow::ensure!(fs2::FileExt::try_lock_exclusive(&file).is_ok(), "当前配置还有其它 Eclipse 窗口或命令，请先退出后再迁移");
    }
    Ok(())
}

fn absolute_path(path: &Path) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(path.is_absolute(), "profile directory must be absolute");
    let mut tail = Vec::new();
    let mut parent = path;
    while !parent.try_exists()? {
        let name = parent.file_name().ok_or_else(||anyhow::anyhow!("profile directory unavailable"))?;
        anyhow::ensure!(name != "." && name != "..", "profile directory must be normalized");
        tail.push(name);
        parent = parent.parent().ok_or_else(||anyhow::anyhow!("profile directory unavailable"))?;
    }
    let mut normalized = parent.canonicalize()?;
    for name in tail.into_iter().rev() { normalized.push(name); }
    Ok(normalized)
}

pub(crate) fn validate_relocation(source: &crate::Config, destination: &Path) -> anyhow::Result<()> {
    let target = absolute_path(destination)?;
    for path in [&source.data_dir, &source.state_dir] {
        let original = absolute_path(path)?;
        anyhow::ensure!(!target.starts_with(&original) && !original.starts_with(&target),
            "新配置目录不能与当前数据或状态目录相同、包含或互相嵌套");
    }
    if destination.try_exists()? {
        let meta = fs::symlink_metadata(destination)?;
        anyhow::ensure!(meta.is_dir() && !meta.file_type().is_symlink(), "新配置位置必须是普通目录");
        anyhow::ensure!(fs::read_dir(destination)?.next().is_none(), "新目录已有内容，不能覆盖另一份配置；请选择空目录");
    }
    Ok(())
}

pub(crate) fn validate_paths(source: &crate::Config, target: &crate::Config) -> anyhow::Result<()> {
    let data = absolute_path(&target.data_dir)?;
    let state = absolute_path(&target.state_dir)?;
    anyhow::ensure!(!data.starts_with(&state) && !state.starts_with(&data),
        "数据和状态目录必须分开，不能相同或嵌套");
    anyhow::ensure!(source.data_dir != target.data_dir || source.state_dir != target.state_dir,
        "配置目录没有变化");
    for (old, new) in [(&source.data_dir, &target.data_dir), (&source.state_dir, &target.state_dir)] {
        if old != new {
            anyhow::ensure!(!new.components().any(|part| matches!(part, std::path::Component::ParentDir)),
                "新目录不能包含上级路径");
            validate_relocation(source, new)?;
        }
    }
    Ok(())
}

fn copy_tree(original: &Path, staged: &Path, nested: Option<&Path>) -> anyhow::Result<()> {
    if !original.try_exists()? { return Ok(()); }
    let files = snapshot_with_cache(original, true, nested)?;
    for (relative, expected) in &files {
        let bytes = fs::read(original.join(relative))?;
        anyhow::ensure!(<[u8;32]>::from(Sha256::digest(&bytes)) == *expected, "配置在复制期间发生变化，原目录已保留");
        crate::private_file::write_atomic(&staged.join(relative), &bytes)?;
    }
    anyhow::ensure!(snapshot_with_cache(original, true, nested)? == files, "配置在复制期间发生变化，原目录已保留");
    Ok(())
}

/// Stage next to each destination so each rename stays on one filesystem.
/// Only after all trees are verified may the caller publish the new selector.
/// An unchanged tree never participates in the copy, including its locks.
pub(crate) fn relocate_paths(source: &crate::Config, target: &crate::Config) -> anyhow::Result<()> {
    validate_paths(source, target)?;
    let data = absolute_path(&source.data_dir)?;
    let state = absolute_path(&source.state_dir)?;
    let mut staged = Vec::new();
    for (original, destination, nested, persistent) in [
        (&source.data_dir, &target.data_dir, state.strip_prefix(&data).ok(), true),
        (&source.state_dir, &target.state_dir, data.strip_prefix(&state).ok(), false),
    ] {
        if original == destination { continue; }
        let parent = destination.parent().ok_or_else(||anyhow::anyhow!("profile parent unavailable"))?;
        fs::create_dir_all(parent)?;
        let temporary = tempfile::Builder::new().prefix(".eclipse-relocate-").tempdir_in(parent)?;
        copy_tree(original, temporary.path(), nested)?;
        if persistent {
            for suffix in [Path::new(""), Path::new("server")] {
                crate::service_profile::rebase_copied_connections(
                    &original.join(suffix), &temporary.path().join(suffix), &destination.join(suffix))?;
            }
        }
        staged.push((temporary, destination));
    }
    validate_paths(source, target)?;
    for (temporary, destination) in staged {
        if destination.try_exists()? {
            // Fails on a concurrent writer rather than removing any contents.
            fs::remove_dir(destination)?;
        }
        fs::rename(temporary.path(), destination)?;
    }
    Ok(())
}

#[cfg(test)]
fn relocate(source: &crate::Config, destination: &Path) -> anyhow::Result<()> {
    validate_relocation(source, destination)?;
    relocate_paths(source, &crate::Config::in_profile(destination))
}

pub(crate) fn migrate(legacy: &Path, destination: &Path) -> io::Result<()> {
    if destination.try_exists()? || !legacy.try_exists()? { return Ok(()); }
    let parent = destination.parent().ok_or_else(|| io::Error::other("configuration parent unavailable"))?;
    fs::create_dir_all(parent)?;
    let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(parent.join(".eclipse-migration.lock"))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    if destination.try_exists()? { return Ok(()); }
    let files = snapshot(legacy)?;
    let temporary = parent.join(format!(".eclipse-migration-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&temporary)?;
    let result = (|| {
        for (relative, expected) in &files {
            let bytes = fs::read(legacy.join(relative))?;
            if <[u8; 32]>::from(Sha256::digest(&bytes)) != *expected { return Err(io::Error::other("legacy configuration changed during migration; original data was preserved")); }
            crate::private_file::write_atomic(&temporary.join(relative), &bytes)?;
        }
        if snapshot(legacy)? != files { return Err(io::Error::other("legacy configuration changed during migration; original data was preserved")); }
        fs::rename(&temporary, destination)
    })();
    if temporary.exists() { let _ = fs::remove_dir_all(&temporary); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relocation_copies_flat_profiles_nested_state_only_as_state() {
        let root = std::env::temp_dir().join(format!("eclipse-flat-profile-{}", uuid::Uuid::new_v4()));
        let original = root.join("Eclipse");
        let state = original.join("state");
        let source = crate::Config { data_dir: original.clone(), state_dir: state.clone(), signaling_host: String::new() };
        fs::create_dir_all(state.join("stream-workspace-v3-test")).unwrap();
        fs::write(state.join("stream-workspace-v3-test/endpoint.json"), b"temporary").unwrap();
        fs::write(state.join("log.jsonl"), b"state").unwrap();
        fs::create_dir_all(original.join("plugin/state")).unwrap();
        fs::write(original.join("plugin/state/settings.json"), b"persistent").unwrap();

        let target = root.join("portable");
        relocate(&source, &target).unwrap();
        assert!(!target.join("data/state").exists());
        assert!(!target.join("state/stream-workspace-v3-test").exists());
        assert_eq!(fs::read(target.join("state/log.jsonl")).unwrap(), b"state");
        assert_eq!(fs::read(target.join("data/plugin/state/settings.json")).unwrap(), b"persistent");
        assert!(state.join("stream-workspace-v3-test/endpoint.json").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn migration_preserves_identity_original_and_existing_new_preferences() {
        let root = std::env::temp_dir().join(format!("eclipse-legacy-migration-{}", uuid::Uuid::new_v4()));
        let legacy = root.join("uu-remote"); let destination = root.join("eclipse");
        let original = crate::device_trust::TrustStore::open(legacy.join("device-trust")).unwrap();
        fs::write(legacy.join("gui-settings.json"), b"original preferences").unwrap();
        fs::create_dir_all(legacy.join("cache")).unwrap(); fs::write(legacy.join("cache/not-profile"), b"cache").unwrap();
        migrate(&legacy, &destination).unwrap();
        let copied = crate::device_trust::TrustStore::open(destination.join("device-trust")).unwrap();
        assert_eq!(original.card("Original").id(), copied.card("Copy").id());
        assert!(legacy.join("gui-settings.json").is_file()); assert!(!destination.join("cache").exists());
        fs::write(destination.join("gui-settings.json"), b"new preferences").unwrap();
        migrate(&legacy, &destination).unwrap();
        assert_eq!(fs::read(destination.join("gui-settings.json")).unwrap(), b"new preferences");
        assert_eq!(fs::read(legacy.join("gui-settings.json")).unwrap(), b"original preferences");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relocation_copies_data_state_cache_and_identity_without_runtime_capabilities() {
        let root=std::env::temp_dir().join(format!("eclipse-relocation-{}",uuid::Uuid::new_v4()));
        let source=crate::Config::in_profile(&root.join("original"));
        fs::create_dir_all(source.at("cache")).unwrap();
        fs::create_dir_all(source.state_dir.join("stream-workspace-v3-owned")).unwrap();
        fs::create_dir_all(source.state_dir.join("tailscale/node")).unwrap();
        fs::write(source.state_dir.join("tailscale/endpoint.json"),b"process-only").unwrap();
        fs::write(source.state_dir.join("tailscale/node/identity"),b"persisted").unwrap();
        fs::write(source.at("cache/image"),b"image cache").unwrap();
        fs::write(source.at("settings.json"),b"settings").unwrap();
        fs::write(source.at("active.lock"),b"lock").unwrap();
        fs::write(source.state_dir.join("log.jsonl"),b"diagnostics").unwrap();
        fs::write(source.state_dir.join("stream-workspace-v3-owned/endpoint.json"),b"session secret").unwrap();
        let identity=crate::device_trust::TrustStore::open(source.at("device-trust")).unwrap().card("Original").id();
        let request=crate::config::ProfileRelocation::prepare(&source,&root.join("moved")).unwrap();
        let copied=request.copy().unwrap();
        assert_eq!(fs::read(copied.at("cache/image")).unwrap(),b"image cache");
        assert_eq!(fs::read(copied.state_dir.join("log.jsonl")).unwrap(),b"diagnostics");
        assert!(!copied.at("active.lock").exists());
        assert!(!copied.state_dir.join("stream-workspace-v3-owned").exists());
        assert!(!copied.state_dir.join("tailscale/endpoint.json").exists());
        assert_eq!(fs::read(copied.state_dir.join("tailscale/node/identity")).unwrap(),b"persisted");
        assert_eq!(crate::device_trust::TrustStore::open(copied.at("device-trust")).unwrap().card("Copied").id(),identity);
        assert_eq!(fs::read(source.at("settings.json")).unwrap(),b"settings");
        assert!(request.copy().is_err(),"an existing destination must never be overwritten");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn split_migration_can_move_either_tree_and_rejects_overlap_or_partial_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = crate::Config::in_profile(&root.join("app"));
        fs::create_dir_all(&source.data_dir).unwrap();
        fs::create_dir_all(&source.state_dir).unwrap();
        fs::write(source.data_dir.join("settings"), b"identity").unwrap();
        fs::write(source.state_dir.join("state"), b"history").unwrap();
        let mut target = source.clone();
        target.state_dir = root.join("state-only");
        relocate_paths(&source, &target).unwrap();
        assert_eq!(fs::read(target.state_dir.join("state")).unwrap(), b"history");
        assert_eq!(fs::read(source.state_dir.join("state")).unwrap(), b"history");
        let mut data_only = target.clone();
        data_only.data_dir = root.join("separate/data-files");
        relocate_paths(&target, &data_only).unwrap();
        assert_eq!(fs::read(data_only.data_dir.join("settings")).unwrap(), b"identity");
        let mut bad = data_only.clone();
        bad.data_dir = root.join("should-not-exist");
        assert!(relocate_paths(&source, &bad).is_err());
        assert!(!bad.data_dir.exists());
        bad.state_dir = bad.data_dir.join("nested");
        assert!(relocate_paths(&source, &bad).is_err());
        bad.state_dir = bad.data_dir.clone();
        assert!(relocate_paths(&source, &bad).is_err());
        bad.state_dir = root.join("other-volume/logs");
        relocate_paths(&source, &bad).unwrap();
        assert_eq!(fs::read(bad.state_dir.join("state")).unwrap(), b"history");
        assert_eq!(fs::read(bad.data_dir.join("settings")).unwrap(), b"identity");
    }

    #[test]
    fn relocation_rejects_nested_targets_and_live_profile_writers() {
        let root=std::env::temp_dir().join(format!("eclipse-relocation-live-{}",uuid::Uuid::new_v4()));
        let source=crate::Config::in_profile(&root.join("original"));
        fs::create_dir_all(&source.data_dir).unwrap();
        fs::create_dir_all(&source.state_dir).unwrap();
        for target in [&source.data_dir, &source.data_dir.join("nested"), &root] {
            assert!(crate::config::ProfileRelocation::prepare(&source,target).is_err());
        }
        let shared=profile_lease(&source.data_dir,false).unwrap();
        assert!(profile_lease(&source.data_dir,true).is_err());
        drop(shared);
        assert!(profile_lease(&source.data_dir,true).is_ok());
        let marker=source.at(".eclipse-process-another.lock");
        let other=fs::OpenOptions::new().read(true).write(true).create_new(true).open(&marker).unwrap();
        fs2::FileExt::lock_exclusive(&other).unwrap();
        assert!(crate::config::ProfileRelocation::prepare(&source,&root.join("new")).is_err());
        drop(other);
        assert!(crate::config::ProfileRelocation::prepare(&source,&root.join("new")).is_ok());
        fs::remove_dir_all(root).unwrap();
    }
}

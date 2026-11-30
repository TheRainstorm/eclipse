//! Local user configuration only. Validate the legacy domain object before
//! publishing YAML. A concurrent edit or migration always wins over defaults.
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Yaml,
}
impl Format {
    pub fn decode<T: DeserializeOwned>(self, bytes: &[u8]) -> Result<T> {
        match self {
            Self::Json => Ok(serde_json::from_slice(bytes)?),
            Self::Yaml => from_yaml(bytes),
        }
    }
}
pub fn from_yaml<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(yaml_serde::from_slice(bytes)?)
}
pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    Ok(yaml_serde::to_string(value)?.into_bytes())
}

pub fn create_if_absent(path: &Path, bytes: &[u8]) -> Result<bool> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut new = tempfile::NamedTempFile::new_in(parent)?;
    new.write_all(bytes)?;
    new.as_file().sync_all()?;
    match new.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.error).with_context(|| format!("create configuration {}", path.display())),
    }
}

pub(crate) fn bytes(path: &Path, max: usize, private: bool) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if private {
        ensure!(
            metadata.is_file() && !metadata.is_symlink(),
            "invalid private config file: {}",
            path.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                metadata.permissions().mode() & 0o077 == 0,
                "private config requires mode 600: {}",
                path.display()
            );
        }
    }
    let file = fs::File::open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "configuration must be a regular file: {}",
        path.display()
    );
    let mut data = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() <= max,
        "configuration exceeds size limit: {}",
        path.display()
    );
    Ok(Some(data))
}

/// Read an explicitly named configuration. Its location belongs to the caller:
/// unlike profile migration, this operation never creates a sibling file.
pub fn read_document<T: DeserializeOwned>(path: &Path, max: usize) -> Result<T> {
    let data = bytes(path, max, false)?
        .with_context(|| format!("missing configuration: {}", path.display()))?;
    let format = if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("json"))
    {
        Format::Json
    } else {
        Format::Yaml
    };
    format.decode(&data)
}

pub fn read_with<T>(
    path: &Path,
    max: usize,
    decode: impl Fn(Format, &[u8]) -> Result<T>,
) -> Result<Option<T>> {
    read(path, max, false, decode)
}
pub(crate) fn read_private_with<T>(
    path: &Path,
    max: usize,
    decode: impl Fn(Format, &[u8]) -> Result<T>,
) -> Result<Option<T>> {
    read(path, max, true, decode)
}
fn read<T>(
    path: &Path,
    max: usize,
    private: bool,
    decode: impl Fn(Format, &[u8]) -> Result<T>,
) -> Result<Option<T>> {
    if let Some(data) = bytes(path, max, private)? {
        return Ok(Some(decode(Format::Yaml, &data)?));
    }
    let legacy = path.with_extension("json");
    let Some(original) = bytes(&legacy, max, private)? else {
        return Ok(None);
    };
    let value = decode(Format::Json, &original)?;
    // Transcode the complete document. Older optional or extension-owned
    // fields survive even when the consumer reads just a subset.
    let yaml = encode(&serde_json::from_slice::<serde_json::Value>(&original)?)?;
    ensure!(
        yaml.len() <= max,
        "migrated configuration exceeds size limit"
    );
    match create_if_absent(path, &yaml) {
        Ok(true) => return Ok(Some(value)),
        Ok(false) => {}
        Err(error)
            if error.downcast_ref::<io::Error>().is_some_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                )
            }) =>
        {
            // Some existing selectors live beside an administrator-installed
            // executable. Keep them readable until the owner can migrate them.
            if let Some(winner) = bytes(path, max, private)? {
                return Ok(Some(decode(Format::Yaml, &winner)?));
            }
            return Ok(Some(value));
        }
        Err(error) => return Err(error),
    }
    let winner = bytes(path, max, private)?.context("configuration changed during migration")?;
    Ok(Some(decode(Format::Yaml, &winner)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_preserves_legacy_and_a_malformed_yaml_is_authoritative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.yaml");
        fs::write(
            path.with_extension("json"),
            br#"{"count":42,"extra":"001"}"#,
        )
        .unwrap();
        let load = || read_with(&path, 1024, |fmt, b| fmt.decode::<serde_json::Value>(b));
        assert_eq!(load().unwrap().unwrap()["extra"], "001");
        assert!(fs::read_to_string(&path).unwrap().contains("count: 42"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        assert!(!create_if_absent(&path, b"unrelated").unwrap());
        fs::write(&path, b"count: [").unwrap();
        assert!(load().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"count: [");
        assert_eq!(
            fs::read(path.with_extension("json")).unwrap(),
            br#"{"count":42,"extra":"001"}"#
        );
    }
}

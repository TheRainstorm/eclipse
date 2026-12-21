//! Package ordering is independent of the frontend and installation transport.
//! Client and host-service versions are maintained separately: a client-only
//! package keeps the same `service_version` and never replaces the host. When
//! `service_version` changes, source commit time (build time for legacy
//! packages) decides whether the service update is newer. Version strings are
//! never parsed or ordered numerically.

use anyhow::{ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};

pub const DEFERRED_HOST: i32 = 10;
pub const DEFERRED_INSTALLATION: i32 = 11;
pub const SUPERSEDED: i32 = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub revision: String,
    /// Client/package version compiled into the desktop application.
    pub client_version: Option<String>,
    /// Independent Windows host-service version: the first client version
    /// that supports this service build. Client-only updates keep it
    /// unchanged; a service update sets it to the current client version.
    /// It is an identity/display value, never ordered semantically.
    pub service_version: Option<String>,
    /// Source commit timestamp in UTC. Preferred ordering key when the service
    /// version changes.
    pub source_committed_at: Option<String>,
    /// Digest of the complete package payload inventory.
    pub build: String,
    /// Legacy ordering fallback when `source_committed_at` is unavailable.
    pub built_at_utc: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceOrder {
    /// Same revision, or same service version: this package does not carry a
    /// host-service update (client-only change).
    Unchanged,
    /// The service version changed and the candidate is newer by commit/build
    /// time.
    Newer,
    /// The service version changed but the candidate is not newer.
    NotNewer,
    /// Service version or ordering metadata was unavailable. The non-elevated
    /// frontend may allow one elevated verification attempt; the elevated
    /// installer must not guess.
    Unknown,
}

impl Package {
    pub fn read(directory: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(directory.join("version.json"))?
            .take(64 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 64 * 1024, "package manifest is too large");
        Self::from_manifest(&serde_json::from_slice(&bytes)?)
    }

    pub fn from_manifest(manifest: &Value) -> Result<Self> {
        let revision = manifest["source_commit"]
            .as_str()
            .context("missing package revision")?;
        ensure!(
            revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid package revision"
        );
        ensure!(manifest["sha256"].is_object(), "missing package payload identity");
        let client_version = display_version(manifest.get("client_version"));
        let service_version = display_version(manifest.get("service_version"));
        let source_committed_at = utc_timestamp(manifest.get("source_committed_at"));
        let built_at_utc = utc_timestamp(manifest.get("built_at_utc"));
        Ok(Self {
            revision: revision.into(),
            client_version,
            service_version,
            source_committed_at,
            build: hex::encode(Sha256::digest(serde_json::to_vec(&manifest["sha256"])?)),
            built_at_utc,
        })
    }

    pub fn has_order_metadata(&self) -> bool {
        self.service_version.is_some()
            && (self.source_committed_at.as_deref().and_then(utc_key).is_some()
                || self.built_at_utc.as_deref().and_then(utc_key).is_some())
    }

    /// Compare this candidate with an installed service record.
    ///
    /// The independent `service_version` is the server-change identity: the
    /// same value means the candidate is a client-only update and leaves the
    /// installed service untouched. A changed value is ordered by source
    /// commit time, falling back to package build time for legacy manifests;
    /// the version text itself is never compared numerically.
    pub fn compare_service(
        &self,
        installed_revision: &str,
        installed_service_version: Option<&str>,
        installed_committed_at: Option<&str>,
        installed_built_at: Option<&str>,
    ) -> ServiceOrder {
        if self.revision == installed_revision {
            return ServiceOrder::Unchanged;
        }
        let (Some(candidate), Some(installed)) =
            (self.service_version.as_deref(), installed_service_version)
        else {
            return ServiceOrder::Unknown;
        };
        if candidate == installed {
            return ServiceOrder::Unchanged;
        }
        if let (Some(new), Some(old)) = (
            self.source_committed_at.as_deref().and_then(utc_key),
            installed_committed_at.and_then(utc_key),
        ) {
            return if new > old {
                ServiceOrder::Newer
            } else {
                ServiceOrder::NotNewer
            };
        }
        if let (Some(new), Some(old)) = (
            self.built_at_utc.as_deref().and_then(utc_key),
            installed_built_at.and_then(utc_key),
        ) {
            return if new > old {
                ServiceOrder::Newer
            } else {
                ServiceOrder::NotNewer
            };
        }
        ServiceOrder::Unknown
    }
}

fn display_version(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| valid_display_version(text))
        .map(str::to_owned)
}

fn valid_display_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
}

fn utc_timestamp(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| utc_key(text).is_some())
        .map(str::to_owned)
}

/// Normalize UTC ISO-8601 timestamps, including omitted or fractional seconds,
/// into a lexically ordered fixed-width key.
fn utc_key(value: &str) -> Option<[u8; 29]> {
    let body = value.strip_suffix("+00:00").or_else(|| value.strip_suffix('Z'))?;
    let (seconds, fraction) = body.split_once('.').unwrap_or((body, ""));
    let bytes = seconds.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || fraction.len() > 9
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || bytes
            .iter()
            .enumerate()
            .any(|(i, b)| ![4, 7, 10, 13, 16].contains(&i) && !b.is_ascii_digit())
    {
        return None;
    }
    let number = |start| (bytes[start] - b'0') * 10 + bytes[start + 1] - b'0';
    if !(1..=12).contains(&number(5))
        || !(1..=31).contains(&number(8))
        || number(11) > 23
        || number(14) > 59
        || number(17) > 59
    {
        return None;
    }
    let mut key = [b'0'; 29];
    key[..19].copy_from_slice(bytes);
    key[19] = b'.';
    key[20..20 + fraction.len()].copy_from_slice(fraction.as_bytes());
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(
        revision: &str,
        service_version: Option<&str>,
        source_committed_at: Option<&str>,
        built_at_utc: Option<&str>,
    ) -> Package {
        Package {
            revision: revision.repeat(40),
            client_version: Some("0.25.9-rc1".into()),
            service_version: service_version.map(str::to_owned),
            source_committed_at: source_committed_at.map(str::to_owned),
            build: "c".repeat(64),
            built_at_utc: built_at_utc.map(str::to_owned),
        }
    }

    fn manifest() -> serde_json::Value {
        serde_json::json!({
            "format_version": 5,
            "plugin_sdk_id": "a".repeat(64),
            "plugin_runtime": ["uu_plugin_sdk.dll", "std-0123456789abcdef.dll"],
            "source_commit": "a".repeat(40),
            "client_version": "0.26.0-rc1",
            "service_version": "0.25.9-rc1",
            "source_committed_at": "2026-12-21T09:09:10+00:00",
            "built_at_utc": "2026-12-21T09:11:30.981507+00:00",
            "sha256": {
                "eclipse-cli.exe": "1".repeat(64),
                "eclipse.exe": "2".repeat(64),
                "libgcc_s_seh-1.dll": "3".repeat(64),
                "libstdc++-6.dll": "4".repeat(64),
                "libvpl.dll": "5".repeat(64),
                "libpyrowave-shared-1.dll": "6".repeat(64),
                "uu_plugin_sdk.dll": "7".repeat(64),
                "std-0123456789abcdef.dll": "8".repeat(64)
            }
        })
    }

    #[test]
    fn manifest_keeps_client_and_service_versions_independently() {
        let parsed = Package::from_manifest(&manifest()).unwrap();
        assert_eq!(parsed.client_version.as_deref(), Some("0.26.0-rc1"));
        assert_eq!(parsed.service_version.as_deref(), Some("0.25.9-rc1"));
        assert_eq!(parsed.source_committed_at.as_deref(), Some("2026-12-21T09:09:10+00:00"));
        let mut invalid = manifest();
        invalid["service_version"] = serde_json::json!("0.25.9 rc1");
        let parsed = Package::from_manifest(&invalid).unwrap();
        assert!(parsed.service_version.is_none());
        assert!(!parsed.has_order_metadata());
    }

    #[test]
    fn same_service_version_means_client_only_update_even_with_newer_commit() {
        let candidate = package(
            "b",
            Some("0.25.9-rc1"),
            Some("2026-12-21T10:00:00+00:00"),
            Some("2026-12-21T10:01:00+00:00"),
        );
        assert_eq!(
            candidate.compare_service(
                &"a".repeat(40),
                Some("0.25.9-rc1"),
                Some("2026-12-20T00:00:00+00:00"),
                Some("2026-12-20T00:01:00+00:00"),
            ),
            ServiceOrder::Unchanged
        );
    }

    #[test]
    fn changed_service_version_uses_commit_time_not_numeric_version_order() {
        let candidate = package(
            "b",
            Some("0.25.9-rc1"),
            Some("2026-12-21T00:00:00+00:00"),
            Some("2026-12-21T00:01:00+00:00"),
        );
        assert_eq!(
            candidate.compare_service(
                &"a".repeat(40),
                Some("0.25.9"),
                Some("2026-12-20T00:00:00+00:00"),
                Some("2026-12-20T00:01:00+00:00"),
            ),
            ServiceOrder::Newer
        );
        let older = package(
            "c",
            Some("0.1.0"),
            Some("2026-12-19T00:00:00+00:00"),
            Some("2026-12-22T00:00:00+00:00"),
        );
        assert_eq!(
            older.compare_service(
                &"a".repeat(40),
                Some("999.0.0"),
                Some("2026-12-20T00:00:00+00:00"),
                None,
            ),
            ServiceOrder::NotNewer
        );
    }

    #[test]
    fn legacy_services_fall_back_to_build_time_and_unknown_metadata_stays_unknown() {
        let candidate = package(
            "b",
            Some("0.25.9-rc1"),
            Some("2026-12-21T00:00:00+00:00"),
            Some("2026-12-21T00:30:00+00:00"),
        );
        assert_eq!(
            candidate.compare_service(
                &"a".repeat(40),
                Some("0.25.9"),
                None,
                Some("2026-12-20T00:00:00+00:00"),
            ),
            ServiceOrder::Newer
        );
        assert_eq!(
            candidate.compare_service(&"a".repeat(40), None, None, None),
            ServiceOrder::Unknown
        );
        assert_eq!(
            package("b", Some("0.25.9-rc1"), None, None).compare_service(
                &"a".repeat(40),
                Some("0.25.9"),
                None,
                None,
            ),
            ServiceOrder::Unknown
        );
    }

    #[test]
    fn matching_sources_are_noops() {
        let candidate = package("b", Some("0.25.9-rc1"), Some("2026-12-21T00:00:00+00:00"), None);
        assert_eq!(
            candidate.compare_service(
                &"b".repeat(40),
                Some("0.25.9"),
                Some("2026-12-20T00:00:00+00:00"),
                None,
            ),
            ServiceOrder::Unchanged
        );
    }

    #[test]
    fn timestamps_keep_utc_precision_and_reject_ambiguous_metadata() {
        assert_eq!(
            utc_key("2026-12-21T10:01:02Z"),
            utc_key("2026-12-21T10:01:02.000000+00:00")
        );
        for time in [
            "",
            "2026-12-21T10:01:02+08:00",
            "2026-99-12T10:01:02Z",
            "2026-12-21T25:01:02Z",
            "2026-12-21T10:01:02.invalidZ",
        ] {
            assert!(utc_key(time).is_none());
        }
        let mut invalid = manifest();
        invalid["source_committed_at"] = serde_json::json!("invalid");
        invalid["built_at_utc"] = serde_json::json!("invalid");
        let parsed = Package::from_manifest(&invalid).unwrap();
        assert!(parsed.source_committed_at.is_none());
        assert!(parsed.built_at_utc.is_none());
    }
}

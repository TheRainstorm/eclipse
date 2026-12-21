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
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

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

/// The image path identifies a concrete installation even when its manifest
/// cannot be opened. Only access denial can be resolved by elevation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ManifestState {
    Verified,
    AccessDenied,
    #[default]
    Unavailable,
}

/// Read-only view of the installed or running image. Keep the existing
/// `service status --json` fields independent of local verification details.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BuildVersion {
    pub revision: String,
    #[serde(skip)]
    pub build: String,
    #[serde(skip)]
    pub manifest: ManifestState,
    pub service_version: Option<String>,
    pub source_committed_at: Option<String>,
    pub built_at_utc: Option<String>,
}

impl BuildVersion {
    pub fn label(&self) -> String {
        self.revision.get(..12).unwrap_or(&self.revision).into()
    }

    pub fn service_label(&self) -> String {
        match &self.service_version {
            Some(service) => format!("v{service}"),
            None => format!("{} {}", uu_i18n::text("构建"), self.label()),
        }
    }

    pub fn service_detail(&self) -> String {
        match &self.service_version {
            Some(service) => format!("v{service} ({})", self.label()),
            None => self.service_label(),
        }
    }

    pub fn matches(&self, revision: &str, build: &str) -> bool {
        self.revision == revision && self.build == build
    }

    /// Both the revision and payload digest must agree with the image path.
    pub fn from_image(directory: &Path, revision: &str, build: &str) -> Self {
        let mut image = Self {
            revision: revision.into(),
            build: build.into(),
            ..Self::default()
        };
        match Package::read(directory) {
            Ok(package) if image.matches(&package.revision, &package.build) => {
                image.manifest = ManifestState::Verified;
                image.service_version = package.service_version;
                image.source_committed_at = package.source_committed_at;
                image.built_at_utc = package.built_at_utc;
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                image.manifest = ManifestState::AccessDenied;
            }
            _ => {}
        }
        image
    }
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
    /// A protected manifest needs one elevated check, never a blind install.
    VerifyAccess,
    /// Missing or invalid metadata cannot authorize an automatic update.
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
        ensure!(
            manifest["sha256"].is_object(),
            "missing package payload identity"
        );
        let client_version = display_version(manifest.get("client_version"));
        let service_version = display_version(manifest.get("service_version"));
        let source_committed_at = utc_timestamp(manifest.get("source_committed_at"));
        // A malformed commit field is not a legacy manifest. Keep the display
        // identity, but do not let a fresh rebuild authorize a replacement.
        let built_at_utc =
            if manifest.get("source_committed_at").is_some() && source_committed_at.is_none() {
                None
            } else {
                utc_timestamp(manifest.get("built_at_utc"))
            };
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
        self.service_version.is_some() && self.order_time().is_some()
    }

    fn order_time(&self) -> Option<OffsetDateTime> {
        utc_key(
            self.source_committed_at
                .as_deref()
                .or(self.built_at_utc.as_deref())?,
        )
    }

    /// The registered host is the update target. An already running image
    /// may veto replacement but must never initiate it by itself. Both the
    /// launcher and the installer under its lock apply this same rule.
    pub fn automatic_order(
        &self,
        installed: Option<&BuildVersion>,
        running: Option<&BuildVersion>,
    ) -> ServiceOrder {
        let Some(installed) = installed else {
            return ServiceOrder::Unknown;
        };
        let mut decision = ServiceOrder::Newer;
        for image in std::iter::once(installed).chain(running) {
            match self.compare_service(
                &image.revision,
                image.service_version.as_deref(),
                image.source_committed_at.as_deref(),
                image.built_at_utc.as_deref(),
            ) {
                ServiceOrder::Newer => {}
                ServiceOrder::Unknown
                    if image.manifest == ManifestState::AccessDenied
                        && self.has_order_metadata() =>
                {
                    decision = ServiceOrder::VerifyAccess;
                }
                keep => return keep,
            }
        }
        decision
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
        // Each build has its own time source. A legacy peer must never
        // cause us to discard the other side's commit timestamp.
        let old = installed_committed_at
            .or(installed_built_at)
            .and_then(utc_key);
        match self.order_time().zip(old) {
            Some((new, old)) if new > old => ServiceOrder::Newer,
            Some(_) => ServiceOrder::NotNewer,
            None => ServiceOrder::Unknown,
        }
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

/// Accept only the UTC form emitted by the packager (or Z). RFC 3339
/// permits offsets, leap seconds and extra fractional digits, which would
/// otherwise be normalized or truncated before comparing distinct builds.
fn utc_key(value: &str) -> Option<OffsetDateTime> {
    let body = value
        .strip_suffix("+00:00")
        .or_else(|| value.strip_suffix('Z'))?;
    if body.as_bytes().get(10) != Some(&b'T')
        || body.get(17..19)? == "60"
        || !(body.len() == 19 || (21..=29).contains(&body.len()) && body.as_bytes()[19] == b'.')
    {
        return None;
    }
    OffsetDateTime::parse(value, &Rfc3339).ok()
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
        assert_eq!(
            parsed.source_committed_at.as_deref(),
            Some("2026-12-21T09:09:10+00:00")
        );
        let mut invalid = manifest();
        invalid["service_version"] = serde_json::json!("0.25.9 rc1");
        let parsed = Package::from_manifest(&invalid).unwrap();
        assert!(parsed.service_version.is_none());
        assert!(!parsed.has_order_metadata());
    }

    #[test]
    fn service_labels_never_substitute_the_client_version_or_a_bare_commit() {
        let mut image = BuildVersion {
            revision: "a".repeat(40),
            service_version: Some("0.25.9-rc1".into()),
            ..Default::default()
        };
        assert_eq!(image.service_label(), "v0.25.9-rc1");
        assert_eq!(image.service_detail(), "v0.25.9-rc1 (aaaaaaaaaaaa)");
        image.service_version = None;
        assert_eq!(image.service_label(), "构建 aaaaaaaaaaaa");
        assert_eq!(image.service_detail(), "构建 aaaaaaaaaaaa");
        uu_i18n::with_language(uu_i18n::Language::English, || {
            assert_eq!(image.service_detail(), "Build aaaaaaaaaaaa");
        });
    }

    #[test]
    fn image_metadata_is_bound_to_both_path_identities_and_keeps_the_json_contract() {
        let directory = tempfile::tempdir().unwrap();
        let source = manifest();
        let package = Package::from_manifest(&source).unwrap();
        let image = |revision: &str, build: &str| {
            BuildVersion::from_image(directory.path(), revision, build)
        };
        let read = || image(&package.revision, &package.build);
        assert_eq!(read().manifest, ManifestState::Unavailable);
        let path = directory.path().join("version.json");
        std::fs::write(&path, serde_json::to_vec(&source).unwrap()).unwrap();
        assert_eq!(read().manifest, ManifestState::Verified);
        assert_eq!(
            serde_json::to_value(read()).unwrap(),
            serde_json::json!({
                "revision": package.revision, "service_version": source["service_version"],
                "source_committed_at": source["source_committed_at"], "built_at_utc": source["built_at_utc"]
            })
        );
        for wrong in [
            image(&"b".repeat(40), &package.build),
            image(&package.revision, &"f".repeat(64)),
        ] {
            assert_eq!(wrong.manifest, ManifestState::Unavailable);
            assert_eq!(wrong.service_version, None);
        }
        std::fs::write(&path, b"{}").unwrap();
        assert_eq!(read().manifest, ManifestState::Unavailable);
    }

    #[test]
    fn automatic_deployment_requires_a_new_service_for_both_images() {
        let candidate = package("c", Some("0.25.9-rc1"), Some("2026-12-21T09:51:55Z"), None);
        let old = BuildVersion {
            revision: "a".repeat(40),
            manifest: ManifestState::Verified,
            service_version: Some("0.25.9".into()),
            built_at_utc: Some("2026-12-21T07:30:42.818642+00:00".into()),
            ..Default::default()
        };
        let same = BuildVersion {
            service_version: candidate.service_version.clone(),
            ..old.clone()
        };
        let later = BuildVersion {
            source_committed_at: Some("2026-12-21T10:00:00Z".into()),
            ..old.clone()
        };
        let hidden = BuildVersion {
            revision: "d".repeat(40),
            manifest: ManifestState::AccessDenied,
            ..Default::default()
        };
        let unversioned = BuildVersion {
            service_version: None,
            ..old.clone()
        };
        let order = |installed, running| candidate.automatic_order(installed, running);
        assert_eq!(order(None, Some(&old)), ServiceOrder::Unknown);
        assert_eq!(order(Some(&old), None), ServiceOrder::Newer);
        assert_eq!(order(Some(&old), Some(&old)), ServiceOrder::Newer);
        for image in [&old, &hidden] {
            assert_eq!(order(Some(&same), Some(image)), ServiceOrder::Unchanged);
            assert_eq!(order(Some(image), Some(&same)), ServiceOrder::Unchanged);
            assert_eq!(order(Some(image), Some(&later)), ServiceOrder::NotNewer);
            assert_eq!(order(Some(&later), Some(image)), ServiceOrder::NotNewer);
            assert_eq!(
                order(Some(image), Some(&unversioned)),
                ServiceOrder::Unknown
            );
            assert_eq!(
                order(Some(&unversioned), Some(image)),
                ServiceOrder::Unknown
            );
            assert_eq!(
                order(Some(&hidden), Some(image)),
                ServiceOrder::VerifyAccess
            );
        }
        assert_eq!(order(Some(&old), Some(&hidden)), ServiceOrder::VerifyAccess);
        assert_eq!(
            order(Some(&BuildVersion::default()), None),
            ServiceOrder::Unknown
        );
        let invalid = package("c", Some("0.25.9-rc1"), None, None);
        assert_eq!(
            invalid.automatic_order(Some(&hidden), None),
            ServiceOrder::Unknown
        );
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
    fn each_side_uses_its_own_commit_time_before_legacy_build_time() {
        let early = "2026-12-19T00:00:00Z";
        let middle = "2026-12-20T00:00:00Z";
        let late = "2026-12-21T00:00:00Z";
        let compare = |commit, build, old_commit, old_build| {
            package("b", Some("0.25.9-rc1"), commit, build).compare_service(
                &"a".repeat(40),
                Some("0.25.9"),
                old_commit,
                old_build,
            )
        };
        // Rebuilding old sources later must not replace the newer legacy host.
        assert_eq!(
            compare(Some(early), Some(late), None, Some(middle)),
            ServiceOrder::NotNewer
        );
        assert_eq!(
            compare(Some(late), None, None, Some(middle)),
            ServiceOrder::Newer
        );
        assert_eq!(
            compare(None, Some(middle), Some(early), Some(late)),
            ServiceOrder::Newer
        );
        assert_eq!(
            compare(Some(middle), Some(late), None, Some(middle)),
            ServiceOrder::NotNewer
        );
    }

    #[test]
    fn a_malformed_commit_timestamp_does_not_authorize_a_legacy_fallback() {
        for bad in ["2026-02-29T10:01:02Z", "2026-12-21T10:01:02.Z", "bad"] {
            let mut invalid = manifest();
            invalid["source_committed_at"] = serde_json::json!(bad);
            let parsed = Package::from_manifest(&invalid).unwrap();
            assert_eq!(parsed.service_version.as_deref(), Some("0.25.9-rc1"));
            assert!(!parsed.has_order_metadata(), "{bad}");
        }
    }

    #[test]
    fn matching_sources_are_noops() {
        let candidate = package(
            "b",
            Some("0.25.9-rc1"),
            Some("2026-12-21T00:00:00+00:00"),
            None,
        );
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
        let leap_day = utc_key("2024-02-29T10:01:02.000000001Z").unwrap();
        assert!(leap_day > utc_key("2024-02-29T10:01:02+00:00").unwrap());
        assert_eq!(
            utc_key("2026-12-21T10:01:02Z"),
            utc_key("2026-12-21T10:01:02.000000+00:00")
        );
        for time in [
            "",
            "2026-12-21T10:01:02+08:00",
            "2026-99-12T10:01:02Z",
            "2026-12-21T25:01:02Z",
            "2026-12-21T10:01:60Z",
            "2026-12-21T10:01:02.1234567890Z",
            "2026-12-21 10:01:02Z",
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

//! Service-owned self-hosted entrances. The GUI transfers credential contents;
//! only the protected host chooses paths and writes its configuration.
use crate::device_book::{Service, Store};
use anyhow::{ensure, Result};
use crate::internet::enrollment::{Enrollment, ExistingService};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Inspect,
    Import {
        enrollment: Enrollment,
    },
    Replace {
        previous: ExistingService,
        enrollment: Enrollment,
    },
    SetEnabled {
        revision: String,
        id: String,
        enabled: bool,
    },
    SetVerification {
        revision: String,
        id: String,
        insecure_skip_verify: bool,
    },
    Remove {
        revision: String,
        id: String,
    },
}
/// No private paths or credential contents are returned to an ordinary GUI.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Opaque local identity allocated during account enrollment.
    pub id: String,
    pub name: String,
    pub address: String,
    pub published_name: String,
    pub host_enabled: bool,
    pub token_configured: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure_skip_verify: bool,
    pub certificate_configured: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub revision: String,
    pub entries: Vec<Entry>,
    pub restart_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported: Option<Imported>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Imported {
    pub service_id: String,
    pub device: String,
}
fn revision(services: &[Service]) -> Result<String> {
    // Verification choices are live entrance policy, not configuration or
    // credential revisions. A live choice must not demand a host restart.
    let mut saved = services.to_vec();
    for service in &mut saved {
        service.insecure_skip_verify = false;
    }
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&saved)?)))
}
fn snapshot(store: &Store, active: &[Service]) -> Result<Snapshot> {
    let book = store.read()?;
    let current = revision(&book.services)?;
    Ok(Snapshot {
        imported: None,
        restart_required: current != revision(active)?,
        revision: current,
        entries: book
            .services
            .iter()
            .map(|s| Entry {
                id: s.id.clone(),
                name: s.name.clone(),
                address: s.address.clone(),
                published_name: s.published_name.clone(),
                host_enabled: s.host_enabled,
                token_configured: !s.token_file.as_os_str().is_empty(),
                insecure_skip_verify: s.insecure_skip_verify,
                certificate_configured: s.certificate.is_some(),
            })
            .collect(),
    })
}
pub fn execute(directory: &Path, active: &[Service], request: Request) -> Result<Snapshot> {
    let store = Store::open(directory)?;
    let mut imported = None;
    let result = match request {
        Request::Inspect => Ok(()),
        Request::Import { enrollment } => {
            let service = crate::internet::enrollment::import(directory, &enrollment, true)?;
            imported = Some(Imported { service_id: service.id, device: service.published_name });
            Ok(())
        },
        Request::Replace { previous, enrollment } => {
            let service = crate::internet::enrollment::replace(directory, &enrollment, &previous)?;
            imported = Some(Imported { service_id: service.id, device: service.published_name });
            Ok(())
        }
        Request::SetEnabled { revision: expected, id, enabled } => store.edit(|book| {
            ensure!(revision(&book.services)? == expected, "{}", uu_i18n::text("服务器配置已被其他窗口修改，请刷新后重试"));
            let service = book.service(&id)?.clone();
            if enabled {
                crate::internet::self_hosted::Config {
                    url: service.address, token_file: service.token_file,
                    ca_file: service.certificate, insecure_skip_verify: service.insecure_skip_verify,
                }.validate_local()?;
            }
            book.services.iter_mut().find(|s| s.id == id).unwrap().host_enabled = enabled;
            Ok(())
        }),
        Request::SetVerification { revision: expected, id, insecure_skip_verify } =>
            store.set_verification_checked(&id, insecure_skip_verify, |book| {
                ensure!(revision(&book.services)? == expected, "{}", uu_i18n::text("服务器配置已被其他窗口修改，请刷新后重试"));
                Ok(())
            }).map(|_| ()),
        Request::Remove { revision: expected, id } => store.edit(|book| {
            ensure!(revision(&book.services)? == expected, "{}", uu_i18n::text("服务器配置已被其他窗口修改，请刷新后重试"));
            book.service(&id)?;
            book.remove_service(&id);
            Ok(())
        }),
    };
    result?;
    // Old credential versions stay alive for admitted streams until restart.
    let mut snapshot = snapshot(&store, active)?;
    snapshot.imported = imported;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use zeroize::Zeroizing;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("eclipse-entrances-{}", uuid::Uuid::new_v4())))
        }
        fn request(&self, active: &[Service], request: Request) -> Result<Snapshot> {
            execute(&self.0, active, request)
        }
        fn store(&self) -> Store { Store::open(&self.0).unwrap() }
    }
    impl Drop for Fixture {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    fn enrollment() -> Enrollment {
        Enrollment::new(
            "Generated account".into(),
            format!("wss://signal.example/v1/signal?account={}", "11".repeat(32)),
            Zeroizing::new("ab".repeat(32)),
            None,
        ).unwrap()
    }
    #[test]
    fn replacing_a_turn_entrance_preserves_routes_and_requires_the_same_source() {
        let f = Fixture::new();
        let mut initial = enrollment();
        initial.ca = Some(rcgen::generate_simple_self_signed(vec!["signal.example".into()]).unwrap().cert.pem());
        let original = crate::internet::enrollment::import(&f.0, &initial, false).unwrap();
        let saved = f.store().remember_assistance("Saved", &original.id, "001002003").unwrap();
        let previous = ExistingService { address: original.address.clone(), name: original.name.clone() };
        let mut changed = initial.clone();
        changed.name = "Updated account".into();
        changed.url = changed.url.replace("signal.example", "new.example:9443");
        changed.ca = None;
        changed.token = Zeroizing::new("dc".repeat(32));
        let update = || Request::Replace { previous: previous.clone(), enrollment: changed.clone() };
        let updated = f.request(&[], update()).unwrap();
        assert_eq!(updated.entries.len(), 1);
        let entry = &updated.entries[0];
        assert_eq!(entry.id, original.id);
        assert_eq!(entry.name, changed.name);
        assert!(!entry.host_enabled && !entry.certificate_configured && !entry.insecure_skip_verify);
        let service = f.store().launch(&saved).unwrap().service.unwrap();
        assert_eq!(service.address, changed.url);
        assert_ne!(service.token_file, original.token_file);
        assert!(original.token_file.is_file());
        assert!(f.request(&[], update()).is_err(), "a stale editor must not add a second row");
        assert_eq!(f.store().read().unwrap().services.len(), 1);
    }

    #[test]
    fn replacing_never_overwrites_another_server_or_changes_the_device_key() {
        let f = Fixture::new();
        let a = enrollment();
        let mut b = a.clone();
        b.url = b.url.replace("signal.example", "second.example");
        for item in [&a, &b] {
            f.request(&[], Request::Import { enrollment: item.clone() }).unwrap();
        }
        let previous = ExistingService { address: a.url.clone(), name: a.name.clone() };
        let before = f.store().read().unwrap().services;
        assert!(f.request(&[], Request::Replace { previous: previous.clone(), enrollment: b }).is_err());
        let mut wrong = a.clone();
        wrong.url = wrong.url.replace(&"11".repeat(32), &"12".repeat(32));
        assert!(f.request(&[], Request::Replace { previous, enrollment: wrong }).is_err());
        assert_eq!(f.store().read().unwrap().services, before);
    }

    #[test]
    fn temporary_verification_updates_live_choice_without_a_saved_revision_or_credentials() {
        let f = Fixture::new();
        let first = f.request(&[], Request::Import { enrollment: enrollment() }).unwrap();
        let active = f.store().read().unwrap().services;
        let saved = std::fs::read(f.0.join("connections.yaml")).unwrap();
        let id = first.entries[0].id.clone();
        let changed = f.request(&active, Request::SetVerification {
            revision: first.revision.clone(), id: id.clone(), insecure_skip_verify: true,
        }).unwrap();
        assert!(changed.entries[0].insecure_skip_verify && !changed.restart_required);
        assert_eq!(changed.revision, first.revision);
        assert_eq!(std::fs::read(f.0.join("connections.yaml")).unwrap(), saved);
        assert!(f.store().read().unwrap().services[0].insecure_skip_verify);
        let strict = f.request(&active, Request::SetVerification {
            revision: changed.revision, id, insecure_skip_verify: false,
        }).unwrap();
        assert!(!strict.entries[0].insecure_skip_verify && !strict.restart_required);
        assert_eq!(f.store().read().unwrap().services, active);
    }
    #[test]
    fn account_entrances_import_rotate_enable_and_remove_without_exposing_credentials() {
        let f = Fixture::new();
        let initial = enrollment();
        let first = f.request(&[], Request::Import { enrollment: initial.clone() }).unwrap();
        let id = first.entries[0].id.clone();
        assert_eq!(first.imported.as_ref().unwrap().device, "11".repeat(32));
        assert!(first.restart_required && first.entries[0].token_configured);
        let active = f.store().read().unwrap().services;
        let old = active[0].token_file.clone();
        let encoded = serde_json::to_string(&first).unwrap();
        assert!(!encoded.contains("account-device-") && !encoded.contains(initial.token.as_str()));
        assert!(!f.request(&active, Request::Inspect).unwrap().restart_required);
        let again = f.request(&active, Request::Import { enrollment: initial.clone() }).unwrap();
        assert_eq!(again.revision, first.revision);
        let mut rotated = initial.clone();
        rotated.token = Zeroizing::new("cd".repeat(32));
        rotated.insecure_skip_verify = true;
        let second = f.request(&active, Request::Import { enrollment: rotated }).unwrap();
        assert!(second.restart_required && second.entries[0].insecure_skip_verify);
        assert_eq!(second.entries[0].id, id);
        assert_eq!(std::fs::read(&old).unwrap(), crate::internet::account_client::credential_record(&initial.url, &initial.token).unwrap().as_slice());
        let disabled = f.request(&active, Request::SetEnabled {
            revision: second.revision, id: id.clone(), enabled: false,
        }).unwrap();
        assert!(!disabled.entries[0].host_enabled);
        let profile = crate::device_book::Profile::new("Generated remote", crate::device_book::Destination::Vps {
            service: id.clone(), device: "22".repeat(32),
        });
        f.store().save_device(profile.clone()).unwrap();
        let after = f.request(&active, Request::Remove { revision: disabled.revision, id }).unwrap();
        assert!(after.entries.is_empty());
        assert!(f.store().read().unwrap().device(&profile.id).is_err());
        assert!(old.exists());
    }
    #[test]
    fn invalid_enrollment_and_stale_revision_do_not_change_the_book() {
        let f = Fixture::new();
        let first = f.request(&[], Request::Import { enrollment: enrollment() }).unwrap();
        let before = f.store().read().unwrap().services;
        let mut invalid = enrollment();
        invalid.url = "wss://signal.example/v1/signal?group=retired".into();
        assert!(f.request(&[], Request::Import { enrollment: invalid }).is_err());
        let mut invalid = enrollment();
        invalid.token = Zeroizing::new("invalid".into());
        assert!(f.request(&[], Request::Import { enrollment: invalid }).is_err());
        assert!(f.request(&[], Request::SetEnabled {
            revision: "stale".into(), id: first.entries[0].id.clone(), enabled: false,
        }).is_err());
        assert!(f.request(&[], Request::Remove {
            revision: "stale".into(), id: first.entries[0].id.clone(),
        }).is_err());
        assert_eq!(f.store().read().unwrap().services, before);
        assert_eq!(std::fs::read_dir(&f.0).unwrap().filter_map(|entry| entry.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("account-device-")).count(), 1);
    }
}

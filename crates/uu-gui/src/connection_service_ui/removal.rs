//! Remove the owner entrance, then clean up saved client routes under its lock.
//! A failed second save retains the owner receipt for explicit local cleanup.
use uu_core::{
    device_book::Store,
    service_admin::connections::Snapshot,
    Config,
};

pub(crate) struct Failure {
    pub(crate) owner_snapshot: Option<Snapshot>,
    pub(crate) message: String,
}
pub(crate) fn confirm_owner_absent(snapshot: &Snapshot, address: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !snapshot
            .entries
            .iter()
            .any(|entry| super::address_key(&entry.address) == super::address_key(address)),
        "{}",
        uu_i18n::text("服务器已重新添加，已保留客户端配置；请刷新服务器列表")
    );
    Ok(())
}
pub(crate) fn remove(
    config: &Config,
    address: &str,
    owner: impl FnOnce() -> anyhow::Result<Option<Snapshot>>,
) -> Result<Option<Snapshot>, Failure> {
    let mut snapshot = None;
    let result = (|| -> anyhow::Result<()> {
        let store = Store::open(config.at("device-trust"))?;
        let before = store.read()?;
        let originals: Vec<_> = before
            .services
            .iter()
            .filter(|service| super::address_key(&service.address) == super::address_key(address))
            .cloned()
            .collect();
        // Do not hold a local configuration lock while the IPC is in flight.
        snapshot = owner()?;
        store.edit(|book| {
            anyhow::ensure!(
                !book.services.iter().any(|service| originals
                    .iter()
                    .any(|original| original.id == service.id && original != service)
                    || (super::address_key(&service.address) == super::address_key(address)
                        && !originals.iter().any(|original| original == service))),
                "{}",
                uu_i18n::text("客户端服务器配置已被其他窗口修改，已保留该配置，请刷新后重试")
            );
            for original in &originals {
                book.remove_service(&original.id);
            }
            Ok(())
        })
    })();
    match result {
        Ok(()) => Ok(snapshot),
        Err(error) => Err(Failure {
            owner_snapshot: snapshot,
            message: error.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_checks_the_address_of_a_reimported_owner_instead_of_only_the_old_id() {
        let address = uu_core::internet::enrollment::group_url(
            "wss://203.0.113.10:9443/v1/signal",
            &uuid::Uuid::new_v4(),
        )
        .unwrap();
        let mut snapshot = Snapshot {
            revision: "fresh".into(),
            entries: vec![uu_core::service_admin::connections::Entry {
                id: "new-owner-entry".into(),
                name: "Reimported group".into(),
                address: address.replace("group=", "%67roup="),
                ..Default::default()
            }],
            restart_required: true,
            imported: None,
        };
        assert!(confirm_owner_absent(&snapshot, &address).is_err());
        snapshot.entries[0].address = uu_core::internet::enrollment::group_url(
            "wss://203.0.113.10:9443/v1/signal",
            &uuid::Uuid::new_v4(),
        )
        .unwrap();
        assert!(confirm_owner_absent(&snapshot, &address).is_ok());
    }
    #[test]
    fn removal_cleans_routes_and_keeps_other_servers_and_admitted_credentials() {
        use uu_core::{
            device_book::{Destination, Profile, Route},
            internet::enrollment::{self, Enrollment, Publication},
        };
        let root =
            std::env::temp_dir().join(format!("eclipse-server-remove-{}", uuid::Uuid::new_v4()));
        let config = Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: String::new(),
        };
        let store = Store::open(config.at("device-trust")).unwrap();
        let service = |name: &str| {
            let invitation = Enrollment::new(
                name.into(),
                enrollment::group_url("wss://203.0.113.10:9443/v1/signal", &uuid::Uuid::new_v4())
                    .unwrap(),
                zeroize::Zeroizing::new("ab".repeat(32)),
                None,
            )
            .unwrap();
            enrollment::import(
                &config.at("device-trust"),
                &invitation,
                Publication::PreserveOrDefault("own-host"),
                true,
            )
            .unwrap()
        };
        let first = service("First group");
        let other = service("Other group");
        let profile = Profile::new(
            "Saved device",
            Destination::Vps {
                service: first.id.clone(),
                device: "remote".into(),
            },
        );
        store
            .edit(|book| {
                book.devices.push(profile.clone());
                Ok(())
            })
            .unwrap();
        let mut mixed = Profile::new("Multiple routes", Destination::Vps {
            service: first.id.clone(), device: "remote-2".into(),
        });
        let remaining = Route::new(Destination::Ip { address: "192.0.2.10".into(), legacy_device: None });
        mixed.routes.push(remaining.clone());
        store.save_device(mixed.clone()).unwrap();
        let snapshot = Snapshot {
            revision: "owner-confirmation".into(),
            entries: vec![],
            restart_required: true,
            imported: None,
        };
        let receipt = remove(&config, &first.address, || Ok(Some(snapshot)))
            .unwrap_or_else(|failure| panic!("{}", failure.message))
            .unwrap();
        assert_eq!(receipt.revision, "owner-confirmation");
        let book = store.read().unwrap();
        assert_eq!(book.services, vec![other]);
        assert!(book.device(&profile.id).is_err());
        assert_eq!(book.device(&mixed.id).unwrap().selected_route, remaining.id);
        assert_eq!(book.device(&mixed.id).unwrap().routes.len(), 1);
        assert!(
            first.token_file.is_file(),
            "existing Launch snapshots retain their credential version"
        );
        let raced = service("Concurrent group");
        let raced_profile = Profile::new(
            "New reference",
            Destination::Vps {
                service: raced.id.clone(),
                device: "remote".into(),
            },
        );
        let receipt = remove(&config, &raced.address, || {
            store.edit(|book| {
                book.devices.push(raced_profile);
                Ok(())
            })?;
            Ok(Some(Snapshot {
                revision: "confirmed-before-new-reference".into(),
                entries: vec![],
                restart_required: true,
                imported: None,
            }))
        })
        .unwrap_or_else(|failure| panic!("{}", failure.message))
        .unwrap();
        assert_eq!(receipt.revision, "confirmed-before-new-reference");
        assert!(store.read().unwrap().service(&raced.id).is_err());
        let raced = service("Reconfigured server");
        let failure = remove(&config, &raced.address, || {
            store.edit(|book| {
                book.services.iter_mut().find(|s| s.id == raced.id).unwrap().name = "New name".into();
                Ok(())
            })?;
            Ok(Some(Snapshot {
                revision: "confirmed-before-reconfiguration".into(),
                entries: vec![], restart_required: true, imported: None,
            }))
        }).err().unwrap();
        assert_eq!(failure.owner_snapshot.unwrap().revision, "confirmed-before-reconfiguration");
        assert_eq!(store.read().unwrap().service(&raced.id).unwrap().name, "New name");
        std::fs::remove_dir_all(root).unwrap();
    }
}

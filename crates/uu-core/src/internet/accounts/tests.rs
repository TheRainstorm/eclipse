use super::*;
use std::{
    sync::{Arc, Barrier},
    thread,
};

const ADMIN: &str = "owner@example.test";
const MEMBER: &str = "guest@example.test";
const PASSWORD: &str = "A long example password";
struct Fixture {
    root: PathBuf,
    store: Store,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("eclipse-accounts-{}", uuid::Uuid::new_v4()));
        let store = Store::new(root.join("accounts.json"));
        store.bootstrap(ADMIN, PASSWORD).unwrap();
        Self { root, store }
    }
    fn admin(&self, action: Action) -> Result<View> {
        self.store.manage(ADMIN, PASSWORD, action)
    }
    fn member(&self) {
        self.admin(Action::CreateAccount {
            email: MEMBER.into(),
            password: PASSWORD.into(),
            role: Role::Member,
            permissions: Permissions::default(),
        })
        .unwrap();
    }
    fn enroll(&self, email: &str, id: char, secret: char) -> String {
        self.store
            .enroll(email, PASSWORD, &key(id), "workstation", &key(secret))
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn key(c: char) -> String {
    c.to_string().repeat(64)
}
fn valid<T>(r: Result<T>) {
    r.unwrap();
}
#[test]
fn new_password_length_is_measured_in_utf8_bytes() {
    assert!(!valid_new_password("short-pass!"));
    assert!(valid_new_password("十二字节"));
    assert!(valid_new_password(&"a".repeat(1024)));
    assert!(!valid_new_password(&"a".repeat(1025)));
    assert!(Password::new("short-pass!")
        .err().unwrap().to_string().contains("account_password_length"));
}
#[test]
fn bootstrap_is_exclusive_data_private_and_login_rechecks_current_credentials() {
    let f = Fixture::new();
    assert!(f.store.bootstrap("second@example.test", PASSWORD).is_err());
    f.store.validate().unwrap();
    let bearer = f.enroll(ADMIN, 'a', '1');
    let saved = fs::read_to_string(&f.store.path).unwrap();
    assert!(!saved.contains(PASSWORD) && !saved.contains(&bearer));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&f.store.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(f
        .store
        .manage(ADMIN, "invalid password", Action::List)
        .is_err());
    assert!(f
        .store
        .manage("missing@example.test", PASSWORD, Action::List)
        .is_err());
    let changed = "The rotated example password";
    valid(f.admin(Action::SetPassword {
        email: ADMIN.into(),
        password: changed.into(),
    }));
    assert!(f.admin(Action::List).is_err());
    assert_eq!(
        f.store
            .manage(" Owner@Example.Test ", changed, Action::List)
            .unwrap()
            .role,
        Role::Admin
    );
    fs::write(&f.store.path, b"{").unwrap();
    assert!(f.store.bootstrap(ADMIN, PASSWORD).is_err());
    assert!(f.store.authenticate(&bearer).is_err());
}
#[test]
fn directed_zone_rules_and_device_grants_respect_owner_and_role() {
    let f = Fixture::new();
    f.member();
    let a = f.enroll(ADMIN, 'a', '1');
    f.enroll(ADMIN, 'b', '2');
    let c = f.enroll(MEMBER, 'c', '3');
    assert_eq!(f.store.authorized_targets(&a).unwrap(), vec![key('b')]);
    assert!(f.store.authorized_targets(&c).unwrap().is_empty());
    valid(f.admin(Action::CreateZone {
        email: ADMIN.into(),
        zone: "lab".into(),
        within: false,
    }));
    valid(f.admin(Action::MoveDevice {
        device: key('b'),
        zone: "lab".into(),
    }));
    assert!(!f.store.allowed(&key('a'), &key('b')).unwrap());
    valid(f.admin(Action::SetZoneRule {
        email: ADMIN.into(),
        source: "lab".into(),
        target: "lan".into(),
        allow: true,
    }));
    assert!(f.store.allowed(&key('b'), &key('a')).unwrap());
    assert!(!f.store.allowed(&key('a'), &key('b')).unwrap());
    assert!(f
        .admin(Action::DeleteZone {
            email: ADMIN.into(),
            zone: "lab".into()
        })
        .is_err());
    let grant = |s, t| Action::SetDeviceGrant {
        source: key(s),
        target: key(t),
        allow: true,
    };
    assert!(f.store.manage(MEMBER, PASSWORD, grant('c', 'a')).is_err());
    valid(f.store.manage(MEMBER, PASSWORD, grant('a', 'c')));
    assert_eq!(f.store.authorized_targets(&a).unwrap(), vec![key('c')]);
    assert!(f.store.authorized_targets(&c).unwrap().is_empty());
    let view = f.store.manage(MEMBER, PASSWORD, Action::List).unwrap();
    assert_eq!(view.accounts.len(), 1);
    assert_eq!(view.devices.len(), 1);
    valid(f.admin(Action::SetAccount {
        email: MEMBER.into(),
        role: Role::Member,
        enabled: true,
        permissions: Permissions {
            host: false,
            ..Permissions::default()
        },
    }));
    assert!(f.store.authorized_targets(&a).unwrap().is_empty());
    valid(f.admin(Action::SetAccount {
        email: MEMBER.into(),
        role: Role::Member,
        enabled: false,
        permissions: Permissions::default(),
    }));
    assert!(f.store.authenticate(&c).is_err());
    assert!(f.store.manage(MEMBER, PASSWORD, Action::List).is_err());
}
#[test]
fn approved_guest_requires_target_device_and_revoke_never_revives_old_grants() {
    let f = Fixture::new();
    f.member();
    f.enroll(ADMIN, 'a', '1');
    let permit = || Action::PermitDevice {
        email: ADMIN.into(),
        device: key('b'),
        name: "guest".into(),
        zone: "visitors".into(),
    };
    valid(f.admin(Action::CreateZone {
        email: ADMIN.into(),
        zone: "visitors".into(),
        within: false,
    }));
    valid(f.admin(permit()));
    assert!(f
        .store
        .claim(MEMBER, &key('b'), "guest", &key('2'))
        .is_err());
    assert!(f.store.claim(ADMIN, &key('c'), "guest", &key('2')).is_err());
    assert!(f.store.claim(ADMIN, &key('b'), "guest", &key('1')).is_err());
    let guest = f.store.claim(ADMIN, &key('b'), "guest", &key('2')).unwrap();
    assert_eq!(
        f.store.claim(ADMIN, &key('b'), "guest", &guest).unwrap(),
        guest
    );
    assert!(f.store.claim(ADMIN, &key('a'), "owner", &key('f')).is_err());
    assert!(f.store.authorized_targets(&guest).unwrap().is_empty());
    valid(f.admin(Action::SetDeviceGrant {
        source: key('b'),
        target: key('a'),
        allow: true,
    }));
    assert_eq!(f.store.authorized_targets(&guest).unwrap(), vec![key('a')]);
    let renewed = f.store.claim(ADMIN, &key('b'), "guest", &key('3')).unwrap();
    assert!(f.store.authenticate(&guest).is_err());
    assert_eq!(
        f.store.authorized_targets(&renewed).unwrap(),
        vec![key('a')]
    );
    let before = f.store.access_snapshot().unwrap();
    valid(f.admin(Action::RevokeDevice { device: key('b') }));
    let after = f.store.access_snapshot().unwrap();
    assert!(before.allowed(&key('b'), &key('a')) && before.authenticate(&renewed).is_ok());
    assert!(!after.allowed(&key('b'), &key('a')) && after.authenticate(&renewed).is_err());
    assert!(f.store.authenticate(&renewed).is_err());
    assert!(f
        .store
        .enroll(ADMIN, PASSWORD, &key('b'), "guest", &key('4'))
        .is_err());
    assert!(f
        .store
        .enroll(MEMBER, PASSWORD, &key('b'), "guest", &key('4'))
        .is_err());
    assert!(f
        .store
        .enroll(MEMBER, PASSWORD, &key('c'), "other", &renewed)
        .is_err());
    valid(f.admin(permit()));
    assert!(f.store.claim(ADMIN, &key('b'), "guest", &renewed).is_err());
    let guest = f.store.claim(ADMIN, &key('b'), "guest", &key('4')).unwrap();
    assert!(f.store.authorized_targets(&guest).unwrap().is_empty());
    valid(f.admin(Action::PermitDevice {
        email: MEMBER.into(),
        device: key('c'),
        name: "friend".into(),
        zone: "lan".into(),
    }));
    // An unconsumed invitation cannot reserve someone else's identity globally.
    let own = f.enroll(ADMIN, 'c', '5');
    assert!(f.store.authenticate(&own).is_ok());
    assert!(f
        .store
        .claim(MEMBER, &key('c'), "friend", &key('6'))
        .is_err());
}
#[test]
fn deletion_removes_grants_and_last_admin_demotion_rolls_back() {
    let f = Fixture::new();
    f.member();
    let m = f.enroll(MEMBER, 'a', '1');
    assert!(f
        .admin(Action::SetAccount {
            email: ADMIN.into(),
            role: Role::Member,
            permissions: Permissions::default(),
            enabled: true
        })
        .is_err());
    assert_eq!(f.admin(Action::List).unwrap().role, Role::Admin);
    valid(f.admin(Action::DeleteAccount {
        email: MEMBER.into(),
    }));
    assert!(f.store.authenticate(&m).is_err());
    f.member();
    assert!(f
        .store
        .enroll(MEMBER, PASSWORD, &key('a'), "device", &key('2'))
        .is_err());
}

#[test]
fn releasing_revoked_ownership_does_not_reactivate_credentials_or_grants() {
    let f = Fixture::new();
    f.member();
    let device = key('a');
    let old = f.enroll(MEMBER, 'a', '1');
    f.enroll(ADMIN, 'b', '2');
    let release = || Action::ReleaseDevice {
        device: device.clone(),
        source_email: MEMBER.into(),
    };
    let revoke = || Action::RevokeDevice {
        device: device.clone(),
    };
    let grant = || Action::SetDeviceGrant {
        source: device.clone(),
        target: key('b'),
        allow: true,
    };
    let transfer = |target: &str, zone: &str| Action::TransferDevice {
        device: device.clone(),
        source_email: MEMBER.into(),
        target_email: target.into(),
        name: "workstation".into(),
        zone: zone.into(),
    };
    let denied = |result: Result<View>, code| assert_eq!(result.err().unwrap().to_string(), code);

    denied(f.admin(release()), "device_ownership_changed");
    denied(f.admin(transfer(ADMIN, "lan")), "device_ownership_changed");
    valid(f.admin(grant()));
    assert!(f.store.allowed(&device, &key('b')).unwrap());
    valid(f.store.manage(MEMBER, PASSWORD, revoke()));
    denied(
        f.store.manage(MEMBER, PASSWORD, release()),
        "administrator_required",
    );
    denied(
        f.store.manage(MEMBER, PASSWORD, transfer(ADMIN, "lan")),
        "administrator_required",
    );
    denied(
        f.admin(transfer(MEMBER, "lan")),
        "device_transfer_target_unavailable",
    );
    denied(
        f.admin(transfer("missing@example.test", "lan")),
        "device_transfer_target_unavailable",
    );
    denied(
        f.admin(transfer(ADMIN, "missing")),
        "device_transfer_zone_unavailable",
    );
    valid(f.admin(Action::PermitDevice {
        email: MEMBER.into(),
        device: device.clone(),
        name: "workstation".into(),
        zone: "lan".into(),
    }));
    denied(f.admin(release()), "device_ownership_changed");
    denied(f.admin(transfer(ADMIN, "lan")), "device_ownership_changed");

    valid(f.admin(revoke()));
    let view = f
        .admin(Action::DeleteAccount {
            email: MEMBER.into(),
        })
        .unwrap();
    assert!(view
        .devices
        .iter()
        .any(|d| d.revoked && d.email == MEMBER && d.device == device));
    assert!(view.grants.is_empty());
    // A rule drafted while revoked must not follow a key after ownership is removed.
    valid(f.admin(grant()));
    let view = f.admin(release()).unwrap();
    assert!(!view.devices.iter().any(|d| d.device == device));
    assert!(view.grants.is_empty());
    denied(f.admin(release()), "device_ownership_changed");

    let reopened = Store::new(f.store.path.clone());
    assert_eq!(
        reopened
            .enroll(ADMIN, PASSWORD, &device, "workstation", &old)
            .unwrap_err()
            .to_string(),
        "credential unavailable"
    );
    let new = reopened
        .enroll(ADMIN, PASSWORD, &device, "workstation", &key('3'))
        .unwrap();
    let principal = reopened.authenticate(&new).unwrap();
    assert_eq!(principal.device, device);
    assert_eq!(principal.email, ADMIN);
    assert!(reopened.authenticate(&old).is_err());
}
#[test]
fn independent_file_handles_do_not_lose_concurrent_changes() {
    let f = Fixture::new();
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = (0..2)
        .map(|n| {
            let store = Store::new(f.store.path.clone());
            let b = barrier.clone();
            thread::spawn(move || {
                b.wait();
                store
                    .manage(
                        ADMIN,
                        PASSWORD,
                        Action::CreateZone {
                            email: ADMIN.into(),
                            zone: format!("group-{n}"),
                            within: false,
                        },
                    )
                    .is_ok()
            })
        })
        .collect();
    barrier.wait();
    for w in workers {
        assert!(w.join().unwrap())
    }
    assert_eq!(f.admin(Action::List).unwrap().zones.len(), 3);
}

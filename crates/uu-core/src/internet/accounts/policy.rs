use super::*;

impl Database {
    pub(super) fn create_account(
        &mut self,
        email: String,
        password: Password,
        role: Role,
        permissions: Permissions,
    ) -> Result<()> {
        ensure!(
            !self.accounts.contains_key(&email),
            "account_already_exists"
        );
        self.accounts.insert(
            email,
            Account {
                password,
                role,
                permissions,
                enabled: true,
                zones: BTreeMap::from([("lan".into(), true)]),
                permits: BTreeMap::new(),
            },
        );
        Ok(())
    }
    fn device(&self, id: &str) -> Result<&Device> {
        self.devices
            .get(id)
            .filter(|d| d.token_digest.is_some())
            .context("unknown device")
    }
    fn revoke(&mut self, id: &str) {
        let device = self
            .devices
            .get_mut(id)
            .expect("caller identified a registered device");
        if let Some(digest) = device.token_digest.take() {
            self.retired_tokens.insert(digest);
        }
        device.name.clear();
        device.zone.clear();
        self.clear_grants(id);
    }
    fn clear_grants(&mut self, id: &str) {
        self.grants.retain(|g| g.source != id && g.target != id);
    }
    fn revoked_owner(&self, admin: bool, id: &str, source: &str) -> Result<String> {
        ensure!(admin, "administrator_required");
        let source = normalize_email(source)?;
        ensure!(
            self.devices
                .get(id)
                .is_some_and(|d| d.email == source && d.token_digest.is_none())
                && !self.accounts.values().any(|a| a.permits.contains_key(id)),
            "device_ownership_changed"
        );
        Ok(source)
    }
    pub(super) fn apply(
        &mut self,
        actor: &str,
        action: &Action,
        password: Option<Password>,
    ) -> Result<()> {
        let admin = self.accounts[actor].role == Role::Admin;
        let scoped = |email: &str| -> Result<String> {
            let email = normalize_email(email)?;
            ensure!(admin || email == actor, "account management denied");
            Ok(email)
        };
        match action {
            Action::List => {}
            Action::CreateAccount {
                email,
                role,
                permissions,
                ..
            } => {
                ensure!(admin, "administrator required");
                self.create_account(
                    normalize_email(email)?,
                    password.context("missing verifier")?,
                    *role,
                    *permissions,
                )?;
            }
            Action::SetAccount {
                email,
                role,
                permissions,
                enabled,
            } => {
                ensure!(admin, "administrator required");
                let email = normalize_email(email)?;
                ensure!(email != actor || *enabled, "cannot disable own login");
                let account = self.accounts.get_mut(&email).context("unknown account")?;
                account.role = *role;
                account.permissions = *permissions;
                account.enabled = *enabled;
            }
            Action::DeleteAccount { email } => {
                ensure!(admin, "administrator required");
                let email = normalize_email(email)?;
                ensure!(email != actor, "cannot delete own login");
                self.accounts.remove(&email).context("unknown account")?;
                let devices: Vec<_> = self
                    .devices
                    .iter()
                    .filter(|(_, d)| d.email == email && d.token_digest.is_some())
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in devices {
                    self.revoke(&id);
                }
                self.zone_rules.retain(|r| r.email != email);
            }
            Action::SetPassword { email, .. } => {
                let email = scoped(email)?;
                self.accounts
                    .get_mut(&email)
                    .context("unknown account")?
                    .password = password.context("missing verifier")?;
            }
            Action::CreateZone {
                email,
                zone,
                within,
            }
            | Action::SetZone {
                email,
                zone,
                within,
            } => {
                let email = scoped(email)?;
                valid_zone(zone)?;
                let zones = &mut self
                    .accounts
                    .get_mut(&email)
                    .context("unknown account")?
                    .zones;
                ensure!(
                    zones.contains_key(zone) == matches!(action, Action::SetZone { .. }),
                    "zone missing or already exists"
                );
                zones.insert(zone.clone(), *within);
            }
            Action::DeleteZone { email, zone } => {
                let email = scoped(email)?;
                ensure!(zone != "lan", "cannot delete the default enrollment zone");
                ensure!(
                    !self
                        .devices
                        .values()
                        .any(|d| d.token_digest.is_some() && d.email == email && d.zone == *zone),
                    "move devices before deleting their zone"
                );
                let account = self.accounts.get_mut(&email).context("unknown account")?;
                ensure!(
                    !account.permits.values().any(|permit| permit.zone == *zone),
                    "cancel pending admissions before deleting their zone"
                );
                account.zones.remove(zone).context("unknown zone")?;
                self.zone_rules
                    .retain(|r| r.email != email || (r.source != *zone && r.target != *zone));
            }
            Action::SetZoneRule {
                email,
                source,
                target,
                allow,
            } => {
                let email = scoped(email)?;
                let zones = &self.accounts.get(&email).context("unknown account")?.zones;
                ensure!(
                    source != target && zones.contains_key(source) && zones.contains_key(target),
                    "invalid zone pair"
                );
                let entry = ZoneRule {
                    email,
                    source: source.clone(),
                    target: target.clone(),
                };
                if *allow {
                    self.zone_rules.insert(entry);
                } else {
                    self.zone_rules.remove(&entry);
                }
            }
            Action::MoveDevice { device, zone } => {
                let email = scoped(&self.device(device)?.email)?;
                ensure!(
                    self.accounts[&email].zones.contains_key(zone),
                    "unknown zone"
                );
                self.devices.get_mut(device).unwrap().zone = zone.clone();
            }
            Action::RevokeDevice { device } => {
                let mut found = false;
                for (email, a) in &mut self.accounts {
                    if (admin || email == actor) && a.permits.remove(device).is_some() {
                        found = true;
                    }
                }
                if self
                    .devices
                    .get(device)
                    .is_some_and(|record| admin || record.email == actor)
                {
                    self.revoke(device);
                    found = true;
                }
                ensure!(found, "unknown device");
            }
            Action::ReleaseDevice {
                device,
                source_email,
            } => {
                self.revoked_owner(admin, device, source_email)?;
                // Retired credential digests are independent of device ownership.
                self.devices.remove(device);
                self.clear_grants(device);
            }
            Action::TransferDevice {
                device,
                source_email,
                target_email,
                name,
                zone,
            } => {
                let source = self.revoked_owner(admin, device, source_email)?;
                let target = normalize_email(target_email)?;
                validate_identity_name(device, name)?;
                ensure!(target != source, "device_transfer_target_unavailable");
                let account = self
                    .accounts
                    .get_mut(&target)
                    .filter(|a| a.enabled && a.permissions.enroll)
                    .context("device_transfer_target_unavailable")?;
                ensure!(
                    account.zones.contains_key(zone),
                    "device_transfer_zone_unavailable"
                );
                // Change ownership and reserve the signed claim in the same store update.
                self.devices.get_mut(device).unwrap().email = target;
                account.permits.insert(
                    device.clone(),
                    Permit {
                        name: name.trim().to_owned(),
                        zone: zone.clone(),
                    },
                );
                self.clear_grants(device);
            }
            Action::PermitDevice {
                email,
                device,
                name,
                zone,
            } => {
                let email = scoped(email)?;
                validate_identity_name(device, name)?;
                ensure!(
                    self.devices
                        .get(device)
                        .is_none_or(|d| d.email == email && d.token_digest.is_none()),
                    "device already registered"
                );
                let account = self.accounts.get_mut(&email).context("unknown account")?;
                ensure!(account.zones.contains_key(zone), "unknown zone");
                account.permits.insert(
                    device.clone(),
                    Permit {
                        name: name.trim().to_owned(),
                        zone: zone.clone(),
                    },
                );
            }
            Action::SetDeviceGrant {
                source,
                target,
                allow,
            } => {
                let destination = self.device(target)?;
                scoped(&destination.email)?;
                ensure!(id_valid(source), "invalid source device");
                ensure!(source != target, "self grant is invalid");
                let grant = DeviceGrant {
                    source: source.clone(),
                    target: target.clone(),
                };
                if *allow {
                    self.grants.insert(grant);
                } else {
                    self.grants.remove(&grant);
                }
            }
        }
        ensure!(
            self.accounts
                .values()
                .any(|a| a.enabled && a.role == Role::Admin),
            "last active administrator required"
        );
        Ok(())
    }

    pub(super) fn allowed(&self, source: &str, target: &str) -> bool {
        let (Ok(from), Ok(to)) = (self.device(source), self.device(target)) else {
            return false;
        };
        let (Some(viewer), Some(host)) =
            (self.accounts.get(&from.email), self.accounts.get(&to.email))
        else {
            return false;
        };
        if source == target
            || !viewer.enabled
            || !viewer.permissions.connect
            || !host.enabled
            || !host.permissions.host
        {
            return false;
        }
        if self.grants.contains(&DeviceGrant {
            source: source.into(),
            target: target.into(),
        }) {
            return true;
        }
        if from.email != to.email {
            return false;
        }
        if from.zone == to.zone {
            return viewer.zones.get(&from.zone).copied().unwrap_or(false);
        }
        self.zone_rules.contains(&ZoneRule {
            email: from.email.clone(),
            source: from.zone.clone(),
            target: to.zone.clone(),
        })
    }
    pub(super) fn view(&self, actor: &str) -> Result<View> {
        let role = self.accounts.get(actor).context("unknown account")?.role;
        let visible = |email: &str| role == Role::Admin || email == actor;
        let mut accounts = Vec::new();
        let mut zones = Vec::new();
        for (email, a) in self.accounts.iter().filter(|(email, _)| visible(email)) {
            accounts.push(AccountView {
                email: email.clone(),
                role: a.role,
                permissions: a.permissions,
                enabled: a.enabled,
            });
            zones.extend(a.zones.iter().map(|(zone, within)| ZoneView {
                email: email.clone(),
                zone: zone.clone(),
                within: *within,
            }));
        }
        let mut devices: Vec<_> = self
            .devices
            .iter()
            .filter(|(id, d)| {
                visible(&d.email)
                    && match self.accounts.get(&d.email) {
                        Some(owner) => !owner.permits.contains_key(*id),
                        None => role == Role::Admin && d.token_digest.is_none(),
                    }
            })
            .map(|(device, d)| DeviceView {
                device: device.clone(),
                email: d.email.clone(),
                name: d.name.clone(),
                zone: d.zone.clone(),
                revoked: d.token_digest.is_none(),
                pending: false,
            })
            .collect();
        for (email, account) in self.accounts.iter().filter(|(email, _)| visible(email)) {
            devices.extend(account.permits.iter().map(|(device, p)| DeviceView {
                device: device.clone(),
                email: email.clone(),
                name: p.name.clone(),
                zone: p.zone.clone(),
                revoked: false,
                pending: true,
            }));
        }
        let zone_rules = self
            .zone_rules
            .iter()
            .filter(|r| visible(&r.email))
            .cloned()
            .collect();
        let grants = self
            .grants
            .iter()
            .filter(|g| {
                [&g.source, &g.target]
                    .iter()
                    .any(|id| self.devices.get(*id).is_some_and(|d| visible(&d.email)))
            })
            .cloned()
            .collect();
        Ok(View {
            email: actor.to_owned(),
            role,
            accounts,
            zones,
            devices,
            zone_rules,
            grants,
        })
    }
}
fn valid_zone(zone: &str) -> Result<()> {
    ensure!(
        !zone.is_empty()
            && zone == zone.trim()
            && zone.chars().count() <= 64
            && !zone.chars().any(char::is_control),
        "invalid zone name"
    );
    Ok(())
}

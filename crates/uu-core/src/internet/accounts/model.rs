//! Account management wire types. Responses contain public policy and device
//! identities only. Credentials are write-only parameters.
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    Member,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub enroll: bool,
    pub connect: bool,
    pub host: bool,
}
impl Default for Permissions {
    fn default() -> Self {
        Self {
            enroll: true,
            connect: true,
            host: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    List,
    CreateAccount {
        email: String,
        password: String,
        role: Role,
        permissions: Permissions,
    },
    SetAccount {
        email: String,
        role: Role,
        permissions: Permissions,
        enabled: bool,
    },
    DeleteAccount {
        email: String,
    },
    SetPassword {
        email: String,
        password: String,
    },
    CreateZone {
        email: String,
        zone: String,
        within: bool,
    },
    SetZone {
        email: String,
        zone: String,
        within: bool,
    },
    DeleteZone {
        email: String,
        zone: String,
    },
    SetZoneRule {
        email: String,
        source: String,
        target: String,
        allow: bool,
    },
    MoveDevice {
        device: String,
        zone: String,
    },
    RevokeDevice {
        device: String,
    },
    ReleaseDevice {
        device: String,
        source_email: String,
    },
    TransferDevice {
        device: String,
        source_email: String,
        target_email: String,
        name: String,
        zone: String,
    },
    PermitDevice {
        email: String,
        device: String,
        name: String,
        zone: String,
    },
    SetDeviceGrant {
        source: String,
        target: String,
        allow: bool,
    },
}
impl Drop for Action {
    fn drop(&mut self) {
        if let Self::CreateAccount { password, .. } | Self::SetPassword { password, .. } = self {
            password.zeroize();
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Principal {
    pub permissions: Permissions,
    pub email: String,
    pub device: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountView {
    pub email: String,
    pub role: Role,
    pub permissions: Permissions,
    pub enabled: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceView {
    pub device: String,
    pub email: String,
    pub name: String,
    pub zone: String,
    pub revoked: bool,
    pub pending: bool,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneView {
    pub email: String,
    pub zone: String,
    pub within: bool,
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneRule {
    pub email: String,
    pub source: String,
    pub target: String,
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceGrant {
    pub source: String,
    pub target: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub email: String,
    pub role: Role,
    pub accounts: Vec<AccountView>,
    pub devices: Vec<DeviceView>,
    pub zones: Vec<ZoneView>,
    pub zone_rules: Vec<ZoneRule>,
    pub grants: Vec<DeviceGrant>,
}

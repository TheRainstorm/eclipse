//! A receipt names a logical display. Only live markers authorize its PnP node.
use super::{Error, Result};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(super) enum Node {
    Absent,
    OtherHardware,
    Mtt {
        owner: Option<String>,
        group: Option<String>,
        registration_description: Option<String>,
    },
}

impl Node {
    pub(super) fn matches(&self, token: &str, installed: bool) -> bool {
        let Self::Mtt {
            owner,
            group,
            registration_description,
        } = self
        else {
            return false;
        };
        let expected_group = format!("EclipseVDD-{token}");
        if installed {
            return owner.as_deref() == Some(token) && group.as_deref() == Some(&expected_group);
        }
        if group.as_ref().is_some_and(|value| value != &expected_group) {
            return false;
        }
        match owner {
            Some(owner) => owner == token,
            // A crash after DIF_REGISTERDEVICE but before writing Owner.
            None => {
                registration_description.as_deref()
                    == Some(&format!("Eclipse Virtual Display {token}"))
            }
        }
    }

    pub(super) fn verify(&self, token: &str, installed: bool) -> Result<bool> {
        if matches!(self, Self::Absent) {
            return Ok(false);
        }
        if self.matches(token, installed) {
            Ok(true)
        } else {
            Err(Error::DeviceOwnershipChanged)
        }
    }

    pub(super) fn has_receipt<'a>(
        &self,
        instance: &str,
        receipts: impl Iterator<Item = (&'a str, Uuid)>,
    ) -> bool {
        receipts
            .filter(|(path, _)| path.eq_ignore_ascii_case(instance))
            .any(|(_, token)| self.matches(&token.to_string(), true))
    }
}

// Keep a display stable across disable/enable without giving profiles copied
// from the same configuration directory the same physical Windows identity.
pub(super) fn scoped_id(scope: &str, lease: Uuid) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"Eclipse on-demand display v1\0");
    hash.update(scope.as_bytes());
    hash.update(lease.as_bytes());
    let mut bytes: [u8; 16] = hash.finalize()[..16].try_into().unwrap();
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mtt(owner: Option<&str>, group: Option<&str>, description: Option<&str>) -> Node {
        Node::Mtt {
            owner: owner.map(str::to_owned),
            group: group.map(str::to_owned),
            registration_description: description.map(str::to_owned),
        }
    }

    #[test]
    fn legacy_duplicate_instance_uses_verified_receipt_in_either_order() {
        let (stale, actual) = (Uuid::new_v4(), Uuid::new_v4());
        let token = actual.to_string();
        let node = mtt(Some(&token), Some(&format!("EclipseVDD-{token}")), None);
        let stale_receipt = (r"root\display\original", stale);
        let actual_receipt = (r"ROOT\DISPLAY\original", actual);
        for receipts in [
            [stale_receipt, actual_receipt],
            [actual_receipt, stale_receipt],
        ] {
            assert!(node.has_receipt(stale_receipt.0, receipts.into_iter()));
        }
        assert!(!node.has_receipt(
            stale_receipt.0,
            [stale_receipt, ("other instance", actual)].into_iter()
        ));
        assert!(node.verify(&stale.to_string(), true).is_err());
        assert!(node.verify(&token, true).unwrap());
    }

    #[test]
    fn rollback_requires_its_own_markers_and_distinguishes_missing_from_conflict() {
        let description = Some("Eclipse Virtual Display T");
        let group = Some("EclipseVDD-T");
        for node in [
            mtt(Some("other"), group, description),
            mtt(Some("T"), Some("other group"), description),
            Node::OtherHardware,
        ] {
            assert!(node.verify("T", false).is_err());
            assert!(node.verify("T", true).is_err());
        }
        for node in [mtt(None, None, description), mtt(Some("T"), None, None)] {
            assert!(node.verify("T", false).unwrap());
            assert!(node.verify("T", true).is_err());
        }
        assert!(!Node::Absent.verify("T", true).unwrap());
        assert!(mtt(None, None, None).verify("T", false).is_err());
    }

    #[test]
    fn new_instances_are_stable_per_scope_and_copied_definitions_cannot_collide() {
        let lease = Uuid::new_v4();
        assert_eq!(scoped_id("first", lease), scoped_id("first", lease));
        assert_ne!(scoped_id("first", lease), scoped_id("second", lease));
        assert_ne!(
            scoped_id("first", lease),
            scoped_id("first", Uuid::new_v4())
        );
        assert_ne!(scoped_id("first", lease), lease);
    }
}

//! Persist an authenticated account enrollment in the owning configuration.
//! Credentials are transferred only through the local owner IPC, never via a join code.
use crate::device_book::{Service, Store};
use anyhow::{ensure, Context, Result};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enrollment {
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub delegation: Option<super::account_client::Delegation>,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure_skip_verify: bool,
    pub token: Zeroizing<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<String>,
}
impl Enrollment {
    pub fn new(
        name: String,
        url: String,
        token: Zeroizing<String>,
        ca: Option<String>,
    ) -> Result<Self> {
        let value = Self {
            delegation:None,
            insecure_skip_verify: false,
            name: name.trim().into(),
            url: normalize_url(&url)?,
            token: Zeroizing::new(token.trim().into()),
            ca: ca.map(|pem| format!("{}\n", pem.trim())),
        };
        value.validate()?;
        Ok(value)
    }
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty()
                && self.name.chars().count() <= 64
                && !self.name.chars().any(char::is_control),
            "连接服务名称应为1至64个字符"
        );
        let url = normalize_url(&self.url)?;
        ensure!(
            super::account_client::device_id(&url).is_some(),
            "无效的账号设备凭据"
        );
        ensure!(
            self.token.len() == 64 && self.token.bytes().all(|b| b.is_ascii_hexdigit()),
            "连接服务访问令牌无效"
        );
        if let Some(pem) = &self.ca {
            ensure!(pem.len() <= 64 * 1024, "连接服务证书过大");
            let mut roots = rustls::RootCertStore::empty();
            for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
                roots.add(certificate.context("连接服务证书格式无效")?)?;
            }
            ensure!(!roots.is_empty(), "连接服务证书中没有有效的 PEM 证书");
        }
        Ok(())
    }
}
pub(super) fn normalize_url(address: &str) -> Result<String> {
    let address = address.trim();
    ensure!(
        !address.is_empty() && address.len() <= 2048,
        "连接服务地址无效"
    );
    let value = if address.contains("://") {
        address.into()
    } else {
        format!("wss://{address}")
    };
    let url = url::Url::parse(&value).context("连接服务地址无效")?;
    ensure!(
        url.scheme() == "wss"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0),
        "连接服务需要有效的 WSS 地址"
    );
    Ok(url.into())
}

pub fn import(directory: &Path, invitation: &Enrollment, host_enabled: bool) -> Result<Service> {
    invitation.validate()?;
    let store = Store::open(directory)?;
    let address = normalize_url(&invitation.url)?;
    let mut created = Vec::<PathBuf>::new();
    let mut imported = None;
    let result = store.edit(|book| {
        let previous = book
            .services
            .iter()
            .find(|s| normalize_url(&s.address).ok().as_deref() == Some(&address))
            .cloned();
        let id = previous
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let published_name =
            super::account_client::device_id(&address).context("无效的账号设备标识")?;
        let record = super::account_client::credential_with_delegation(&address,&invitation.token,invitation.delegation.clone())?;
        let token_file = if let Some(service) = previous.as_ref().filter(|s| {
            crate::device_trust::read_private(&s.token_file)
                .ok()
                .as_deref()
                == Some(record.as_ref())
        }) {
            service.token_file.clone()
        } else {
            let path = store.store_account_record(&id,&record)?;
            created.push(path.clone());
            path
        };
        let certificate = if let Some(pem) = &invitation.ca {
            if let Some(path) = previous
                .as_ref()
                .and_then(|s| s.certificate.as_ref())
                .filter(|path| std::fs::read_to_string(path).ok().as_deref() == Some(pem))
            {
                Some(path.clone())
            } else {
                let path = directory.join(format!("service-ca-{id}-{}.pem", uuid::Uuid::new_v4()));
                crate::private_file::write_atomic(&path, pem.as_bytes())?;
                created.push(path.clone());
                Some(path)
            }
        } else {
            // A temporary bypass during enrollment is not a request to
            // discard an already configured trust anchor.
            previous.as_ref().and_then(|service| service.certificate.clone())
        };
        let service = Service {
            insecure_skip_verify: false,
            id,
            name: invitation.name.clone(),
            address: address.clone(),
            token_file,
            certificate,
            host_enabled,
            published_name,
        };
        if let Some(previous) = book.services.iter_mut().find(|s| s.id == service.id) {
            *previous = service.clone();
        } else {
            book.services.push(service.clone());
        }
        imported = Some(service);
        Ok(())
    });
    if result.is_err() {
        if let Ok(book) = store.read() {
            for path in created {
                if !book
                    .services
                    .iter()
                    .any(|s| s.token_file == path || s.certificate.as_ref() == Some(&path))
                {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
    result?;
    let mut service = imported.context("连接服务没有保存成功")?;
    store.set_temporary_verification(&service.id, invitation.insecure_skip_verify)?;
    service.insecure_skip_verify = invitation.insecure_skip_verify;
    Ok(service)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporary_bypass_does_not_discard_the_existing_private_ca() {
        crate::install_crypto_provider();
        let root = tempfile::tempdir().unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["example.test".into()]).unwrap();
        let mut enrollment = Enrollment::new(
            "Account".into(),
            format!("wss://example.test/v1/signal?account={}", "11".repeat(32)),
            Zeroizing::new("ab".repeat(32)),
            Some(cert.cert.pem()),
        ).unwrap();
        let original = import(root.path(), &enrollment, true).unwrap();
        enrollment.ca = None;
        enrollment.insecure_skip_verify = true;
        let current = import(root.path(), &enrollment, true).unwrap();
        assert_eq!(original.certificate, current.certificate);
        assert_eq!(original.token_file, current.token_file);
        assert!(current.insecure_skip_verify);
        let bytes = std::fs::read(root.path().join("connections.yaml")).unwrap();
        let saved: serde_json::Value = crate::config_file::from_yaml(&bytes).unwrap();
        assert!(saved["services"][0]["insecure_skip_verify"].as_bool() != Some(true));
    }
    #[test]
    fn only_account_enrollment_is_accepted() {
        let root =
            std::env::temp_dir().join(format!("eclipse-account-enroll-{}", uuid::Uuid::new_v4()));
        let old = Enrollment::new(
            "Retired".into(),
            "wss://example.test/v1/signal?group=00000000-0000-0000-0000-000000000001".into(),
            Zeroizing::new("ab".repeat(32)),
            None,
        );
        assert!(old.is_err());
        let id = "11".repeat(32);
        let address = format!("wss://example.test/v1/signal?account={id}");
        let mut first = Enrollment::new(
            "Account".into(),
            address,
            Zeroizing::new("ab".repeat(32)),
            None,
        )
        .unwrap();
        let saved = import(&root, &first, true).unwrap();
        assert_eq!(saved.published_name, id);
        assert_eq!(import(&root, &first, true).unwrap(), saved);
        let old_path = saved.token_file.clone();
        first.token = Zeroizing::new("cd".repeat(32));
        first.insecure_skip_verify = true;
        let rotated = import(&root, &first, false).unwrap();
        assert_eq!(rotated.id, saved.id);
        assert_eq!(rotated.published_name, saved.published_name);
        assert_ne!(rotated.token_file, saved.token_file);
        assert!(old_path.is_file() && rotated.insecure_skip_verify && !rotated.host_enabled);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn failed_enrollment_leaves_the_book_and_existing_credentials_intact() {
        let root = std::env::temp_dir().join(format!(
            "eclipse-account-enroll-fail-{}",
            uuid::Uuid::new_v4()
        ));
        let mut valid = Enrollment::new(
            "Account".into(),
            format!("wss://example.test/v1/signal?account={}", "11".repeat(32)),
            Zeroizing::new("ab".repeat(32)),
            None,
        )
        .unwrap();
        let saved = import(&root, &valid, true).unwrap();
        valid.token = Zeroizing::new("invalid".into());
        assert!(import(&root, &valid, true).is_err());
        assert_eq!(
            Store::open(&root).unwrap().read().unwrap().services,
            vec![saved]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

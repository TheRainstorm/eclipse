//! Loopback account server fixture shared by the native transport tests.
use super::{account_client, accounts, relay, self_hosted, server};
use anyhow::Result;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::watch, task::JoinHandle, time::timeout};

pub(super) const EMAIL: &str = "fixture@example.test";
pub(super) const PASSWORD: &str = "generated-account-test-password";

pub(crate) struct AccountLab {
    root: PathBuf,
    pub(super) ca: PathBuf,
    pub(super) base: String,
    pub(super) db: accounts::Store,
    stop: watch::Sender<bool>,
    server: Option<JoinHandle<Result<()>>>,
}

impl AccountLab {
    pub(crate) async fn start(root: &Path, relay: Option<relay::Config>) -> Result<Self> {
        crate::install_crypto_provider();
        std::fs::create_dir_all(root)?;
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let ca = root.join("account-ca.pem");
        let key = root.join("account-key.pem");
        std::fs::write(&ca, certificate.cert.pem())?;
        std::fs::write(&key, certificate.key_pair.serialize_pem())?;
        let accounts = root.join("account-fixture.json");
        let db = accounts::Store::new(accounts.clone());
        db.bootstrap(EMAIL, PASSWORD)?;
        let reserved = std::net::TcpListener::bind("127.0.0.1:0")?;
        let bind = reserved.local_addr()?;
        drop(reserved);
        let (stop, rx) = watch::channel(false);
        let serving = tokio::spawn(server::serve_accounts(
            server::ListenerConfig {
                bind,
                certificate: ca.clone(),
                private_key: key,
                stun: vec![],
            trusted_web_origins: vec!["https://viewer.example.test".into()],
                admin_web_bind: None,
            },
            accounts,
            relay,
            rx,
        ));
        let lab = Self {
            root: root.into(),
            ca,
            base: format!("wss://{bind}"),
            db,
            stop,
            server: Some(serving),
        };
        timeout(Duration::from_secs(4), async {
            loop {
                if tokio::net::TcpStream::connect(bind).await.is_ok() {
                    break;
                }
                anyhow::ensure!(
                    !lab.server.as_ref().unwrap().is_finished(),
                    "fixture server stopped"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(lab)
    }

    pub(crate) fn enroll(&self, name: &str) -> Result<self_hosted::Config> {
        let identity = crate::device_trust::TrustStore::open(
            self.root.join(format!("fixture-{}", uuid::Uuid::new_v4())),
        )?;
        let id = identity.card(name).id();
        let url = format!("{}/v1/signal?account={id}", self.base);
        let token_file = identity.directory().join(format!("fixture-{id}.json"));
        let record =
            account_client::credential_record(&url, &hex::encode(rand::random::<[u8; 32]>()))?;
        crate::private_file::write_atomic(&token_file, &record)?;
        let config = self_hosted::Config {
            url,
            token_file,
            ca_file: Some(self.ca.clone()),
            insecure_skip_verify: false,
        };
        let bearer = account_client::wire_token(&config)?;
        // The actual account WSS tests separately verify the signed enrollment
        // challenge. This fixture calls the trusted store entry directly.
        self.db.enroll(EMAIL, PASSWORD, &id, name, &bearer)?;
        Ok(config)
    }

    pub(crate) async fn close(mut self) {
        self.stop.send_replace(true);
        self.server.take().unwrap().await.unwrap().unwrap();
    }
}
impl Drop for AccountLab {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

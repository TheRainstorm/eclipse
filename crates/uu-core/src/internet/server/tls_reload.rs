//! Re-read the configured certificate pair without replacing live signaling sessions.
use anyhow::{ensure, Context, Result};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio_rustls::TlsAcceptor;
use zeroize::Zeroizing;

const MAX_PEM: usize = 128 * 1024;
const RECHECK: Duration = Duration::from_secs(15);
type Digests = [[u8; 32]; 2];

pub(super) struct Active {
    pub digest: Digests,
    pub acceptor: TlsAcceptor,
}

#[derive(Clone)]
pub(super) struct Files {
    chain: PathBuf,
    key: PathBuf,
}

impl Files {
    pub fn new(chain: PathBuf, key: PathBuf) -> Self {
        Self { chain, key }
    }

    pub fn initial(&self) -> Result<Active> {
        self.load(None)?.context("missing initial TLS configuration")
    }

    pub async fn next(&self, digest: Digests) -> Active {
        let mut warned = false;
        loop {
            tokio::time::sleep(RECHECK).await;
            let files = self.clone();
            let candidate = tokio::task::spawn_blocking(move || files.load(Some(digest)))
                .await.context("read renewed TLS configuration").and_then(|result| result);
            match candidate {
                Ok(Some(tls)) => return tls,
                Ok(None) => warned = false,
                Err(error) if !warned => {
                    warned = true;
                    tracing::warn!(%error, "signaling TLS renewal ignored; keeping the live certificate");
                }
                Err(_) => {}
            }
        }
    }

    fn load(&self, previous: Option<Digests>) -> Result<Option<Active>> {
        let chain = read_pem(&self.chain).context("read TLS chain")?;
        let key = read_pem(&self.key).context("read TLS private key")?;
        let digest = [Sha256::digest(&*chain).into(), Sha256::digest(&*key).into()];
        if previous == Some(digest) {
            return Ok(None);
        }
        let chain = CertificateDer::pem_slice_iter(&chain)
            .collect::<std::result::Result<Vec<_>, _>>().context("decode TLS chain")?;
        let key = PrivateKeyDer::from_pem_slice(&key).context("decode TLS private key")?;
        // The rustls builder verifies the key matches the leaf before accepting a candidate.
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key).context("validate TLS certificate and key pair")?;
        Ok(Some(Active { digest, acceptor: TlsAcceptor::from(Arc::new(config)) }))
    }
}

fn read_pem(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    File::open(path)?.take(MAX_PEM as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_PEM, "TLS PEM too large");
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_and_invalid_pairs_do_not_replace_a_live_acceptor() {
        crate::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path().join("chain.pem"), dir.path().join("key.pem"));
        let first = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        std::fs::write(&files.chain, first.cert.pem()).unwrap();
        std::fs::write(&files.key, first.key_pair.serialize_pem()).unwrap();
        let active = files.initial().unwrap();
        assert!(files.load(Some(active.digest)).unwrap().is_none());

        let renewed = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        std::fs::write(&files.chain, renewed.cert.pem()).unwrap();
        assert!(files.load(Some(active.digest)).is_err());
        std::fs::write(&files.key, renewed.key_pair.serialize_pem()).unwrap();
        let updated = files.load(Some(active.digest)).unwrap().unwrap();
        assert_ne!(updated.digest, active.digest);
        assert!(files.load(Some(updated.digest)).unwrap().is_none());

        std::fs::write(&files.chain, vec![b'x'; MAX_PEM + 1]).unwrap();
        assert!(files.load(Some(updated.digest)).is_err());
    }
}

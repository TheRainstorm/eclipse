//! First contact observes the public leaf by deliberately failing its TLS
//! handshake. No application bytes or secrets are ever sent on that socket.
//! TLS 1.3 then verifies possession of the exact observed/already-pinned key.
use super::*;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{
        verify_tls12_signature, verify_tls13_signature, CryptoProvider, WebPkiSupportedAlgorithms,
    },
    pki_types::{
        pem::PemObject, CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
    },
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
    DigitallySignedStruct, SignatureScheme,
};
use std::path::Path;
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[derive(Debug)]
enum Leaf {
    Observe(Arc<Mutex<Option<Vec<u8>>>>),
    Pinned(Vec<u8>),
}
#[derive(Debug)]
struct Verifier {
    leaf: Leaf,
    algorithms: WebPkiSupportedAlgorithms,
}
impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        use x509_parser::prelude::{FromDer, X509Certificate};
        let invalid = || rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding);
        if end.len() <= 8192 {
            let (remaining, parsed) = X509Certificate::from_der(end).map_err(|_| invalid())?;
            if !remaining.is_empty() {
                return Err(invalid());
            }
            let time = i64::try_from(now.as_secs()).map_err(|_| invalid())?;
            if time < parsed.validity().not_before.timestamp() {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::NotValidYet,
                ));
            }
            if time > parsed.validity().not_after.timestamp() {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::Expired,
                ));
            }
            match &self.leaf {
                Leaf::Observe(slot) => {
                    *slot.lock().unwrap() = Some(end.to_vec());
                }
                Leaf::Pinned(expected) if expected.as_slice() == end.as_ref() => {
                    return Ok(ServerCertVerified::assertion())
                }
                _ => {}
            }
        }
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        cert: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(m, cert, d, &self.algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        cert: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, cert, d, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
async fn connect(
    socket: TcpStream,
    leaf: Leaf,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let algorithms = provider.signature_verification_algorithms;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verifier { leaf, algorithms }))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let server = ServerName::try_from(store::TLS_NAME)?;
    Ok(TlsConnector::from(Arc::new(config))
        .connect(server, socket)
        .await?)
}
pub(super) async fn observe(endpoint: &str) -> Result<(SocketAddr, Vec<u8>)> {
    let socket = TcpStream::connect(endpoint).await?;
    let address = socket.peer_addr()?;
    let observed = Arc::new(Mutex::new(None));
    ensure!(
        connect(socket, Leaf::Observe(observed.clone()))
            .await
            .is_err(),
        "certificate probe unexpectedly completed"
    );
    let certificate = observed
        .lock()
        .unwrap()
        .take()
        .context("IP host did not present a TLS 1.3 certificate")?;
    Ok((address, certificate))
}
pub(super) async fn pinned(
    tcp: TcpStream,
    certificate: &[u8],
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    tcp.set_nodelay(true)?;
    connect(tcp, Leaf::Pinned(certificate.to_vec())).await
}
/// The configuration paths are fixed members of the (possibly protected) host profile.
pub(super) fn configured_file(
    path: &Path,
    limit: usize,
    private: bool,
) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && !meta.is_symlink() && meta.len() <= limit as u64,
        "expected a regular bounded IP WSS configuration file"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "IP WSS configuration cannot be a reparse point"
        );
    }
    crate::config_file::bytes(path, limit, private)?
        .map(zeroize::Zeroizing::new)
        .map(Some)
        .context("IP WSS configuration changed during startup")
}
fn configured_certificate(
    dir: &Path,
    chain_file: &str,
    key_file: &str,
    provider: &CryptoProvider,
) -> Result<Option<Arc<CertifiedKey>>> {
    let certificate = configured_file(&dir.join(chain_file), 64 * 1024, false)?;
    let private = configured_file(&dir.join(key_file), 16 * 1024, true)?;
    let (chain, key) = match (certificate, private) {
        (Some(certificate), Some(private)) => (
            CertificateDer::pem_slice_iter(&certificate)
                .collect::<std::result::Result<Vec<_>, _>>()?,
            PrivateKeyDer::from_pem_slice(&private)?,
        ),
        (None, None) => return Ok(None),
        _ => anyhow::bail!("IP WSS requires both {chain_file} and {key_file}"),
    };
    ensure!(
        chain.first().context("missing IP WSS leaf certificate")?.len() <= 8192,
        "IP WSS leaf certificate too large"
    );
    Ok(Some(Arc::new(CertifiedKey::from_der(chain, key, provider)?)))
}

#[derive(Debug)]
struct Certificates {
    native: Arc<CertifiedKey>,
    browser: Option<Arc<CertifiedKey>>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        // Native clients always use the reserved name, even when dialing an IP
        // or another hostname. Browsers dialing an IP do not send an SNI name.
        if hello.server_name() == Some(store::TLS_NAME) {
            return Some(self.native.clone());
        }
        Some(self.browser.as_ref().unwrap_or(&self.native).clone())
    }
}

pub(super) fn acceptor(dir: &Path, identity: &Identity) -> Result<(TlsAcceptor, Vec<u8>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let native = match configured_certificate(dir, "wss-chain.pem", "wss-key.pem", &provider)? {
        Some(configured) => configured,
        None => Arc::new(CertifiedKey::from_der(
            vec![CertificateDer::from(identity.certificate.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.clone())),
            &provider,
        )?),
    };
    let leaf = native.end_entity_cert()?.to_vec();
    let browser = configured_certificate(
        dir,
        "wss-browser-chain.pem",
        "wss-browser-key.pem",
        &provider,
    )?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Certificates { native, browser }));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((TlsAcceptor::from(Arc::new(config)), leaf))
}

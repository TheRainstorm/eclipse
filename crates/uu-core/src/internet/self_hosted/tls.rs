//! Per-connection TLS configuration for self-hosted WSS.
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    server::ParsedCertificate,
    ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::sync::Arc;

pub(super) fn system_roots() -> anyhow::Result<rustls::RootCertStore> {
    let certificates = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(certificates.certs);
    anyhow::ensure!(
        !roots.is_empty(),
        "no usable system trust anchors for self-hosted WSS"
    );
    Ok(roots)
}

pub(super) fn without_certificate_verification() -> ClientConfig {
    let builder = ClientConfig::builder();
    let algorithms = builder.crypto_provider().signature_verification_algorithms;
    builder
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(UnverifiedServer { algorithms }))
        .with_no_client_auth()
}

#[derive(Debug)]
struct UnverifiedServer {
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for UnverifiedServer {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        ParsedCertificate::try_from(certificate)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{connect, connect_with_verification, send_request, Config, Request};
    use super::*;
    use futures_util::StreamExt;
    use rcgen::generate_simple_self_signed;
    use rustls_pki_types::PrivatePkcs8KeyDer;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn verified_wss_accepts_a_root_from_the_process_system_store() {
        // Configure only the child process' native trust source. Other tests and
        // the machine's real certificate stores keep their normal trust policy.
        const CHILD_URL: &str = "ECLIPSE_NATIVE_ROOT_TEST_URL";
        if let Ok(url) = std::env::var(CHILD_URL) {
            connect(&url, None, None).await.unwrap();
            return;
        }
        crate::install_crypto_provider();
        let cert = generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let certificate =
            std::env::temp_dir().join(format!("eclipse-system-root-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&certificate, cert.cert.pem()).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
            )
            .unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://{}/v1/signal", tcp.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (tcp, _) = tcp.accept().await.unwrap();
            let stream = tls.accept(tcp).await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap();
        });
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "internet::self_hosted::tls::tests::verified_wss_accepts_a_root_from_the_process_system_store"])
            .env(CHILD_URL, url).env("SSL_CERT_FILE", &certificate).env_remove("SSL_CERT_DIR");
        let result = tokio::task::spawn_blocking(move || child.output())
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_file(certificate).unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn verification_opt_out_only_applies_to_the_requested_wss_connection() {
        crate::install_crypto_provider();
        let cert = generate_simple_self_signed(vec!["wrong-host.invalid".into()]).unwrap();
        let ca = std::env::temp_dir().join(format!("eclipse-wss-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&ca, cert.cert.pem()).unwrap();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()).into(),
            )
            .unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://{}/v1/signal?account={}", listener.local_addr().unwrap(), "11".repeat(32));
        let accepting = tokio::spawn(async move {
            let mut accepted = 0;
            for _ in 0..4 {
                let (tcp, _) = listener.accept().await.unwrap();
                if let Ok(tls) = tls.accept(tcp).await {
                    let mut socket = tokio_tungstenite::accept_async(tls).await.unwrap();
                    let request = socket.next().await.unwrap().unwrap();
                    assert!(matches!(
                        serde_json::from_str(request.to_text().unwrap()).unwrap(),
                        Request::Directory { version: 1 }
                    ));
                    accepted += 1;
                }
            }
            accepted
        });
        assert!(connect(&url, None, None).await.is_err());
        assert!(connect(&url, Some(&ca), None).await.is_err());
        // Explicit opt-out ignores even a saved CA file which has since disappeared.
        std::fs::remove_file(&ca).unwrap();
        let token_file = ca.with_extension("token");
        crate::private_file::write_atomic(
            &token_file,
            &crate::internet::account_client::credential_record(&url, &hex::encode(rand::random::<[u8; 32]>())).unwrap(),
        )
        .unwrap();
        let mut endpoint = Config {
            url: url.clone(),
            ca_file: Some(ca),
            token_file,
            insecure_skip_verify: false,
        };
        assert!(endpoint.validate_local().is_err());
        endpoint.insecure_skip_verify = true;
        endpoint.validate_local().unwrap();
        let mut ws=connect_with_verification(&endpoint.url,endpoint.ca_file.as_deref(),None,!endpoint.insecure_skip_verify).await.unwrap();
        send_request(&mut ws,&Request::Directory{version:1}).await.unwrap();
        std::fs::remove_file(endpoint.token_file).unwrap();
        assert!(connect(&url, None, None).await.is_err());
        assert_eq!(accepting.await.unwrap(), 1);
    }
}

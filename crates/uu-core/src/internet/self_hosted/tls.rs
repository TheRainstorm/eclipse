//! Per-connection TLS configuration for self-hosted WSS.
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    server::ParsedCertificate,
    ClientConfig, DigitallySignedStruct, Error, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::sync::Arc;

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
    use super::super::{connect, open, Config, Request};
    use super::*;
    use futures_util::StreamExt;
    use rcgen::generate_simple_self_signed;
    use rustls_pki_types::PrivatePkcs8KeyDer;
    use tokio::net::TcpListener;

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
        let url = format!("wss://{}/v1/signal", listener.local_addr().unwrap());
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
            hex::encode(rand::random::<[u8; 32]>()).as_bytes(),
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
        open(&endpoint, Request::Directory { version: 1 })
            .await
            .unwrap();
        std::fs::remove_file(endpoint.token_file).unwrap();
        assert!(connect(&url, None, None).await.is_err());
        assert_eq!(accepting.await.unwrap(), 1);
    }
}

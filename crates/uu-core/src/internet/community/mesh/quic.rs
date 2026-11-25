//! One real UDP socket for QUIC, STUN and fixed-size standby leases.
use super::{unhex, Point};
use crate::internet::community::{
    signal::{Frame, Wire, MAX_FRAME},
    DatagramMode, MAX_DATAGRAM,
};
use anyhow::{bail, ensure, Context as _, Result};
use quinn::{udp, AsyncUdpSocket, Endpoint, Runtime, TokioRuntime, UdpPoller};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    DigitallySignedStruct, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use std::{
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{net::UdpSocket, sync::mpsc, time::timeout};

pub(super) const SERVER_NAME: &str = "eclipse-community-node.invalid";
const ALPN: &[u8] = b"eclipse-community-2";
const IDLE: Duration = Duration::from_secs(25);

#[derive(Debug)]
struct Pinned {
    certificate: [u8; 32],
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let digest = Sha256::digest(cert.as_ref());
        if bool::from(self.certificate.ct_eq(digest.as_ref())) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, certificate, signature, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, certificate, signature, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config
        .max_concurrent_bidi_streams(1_u32.into())
        .max_concurrent_uni_streams(0_u32.into())
        .max_idle_timeout(Some(IDLE.try_into().unwrap()))
        .stream_receive_window((2 * MAX_FRAME as u32).into())
        .receive_window((2 * MAX_FRAME as u32).into())
        .datagram_receive_buffer_size(None);
    Arc::new(config)
}

fn client_tls(point: &Point) -> Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned {
            certificate: unhex(&point.certificate)?,
            algorithms: provider.signature_verification_algorithms,
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    config.transport_config(transport());
    Ok(config)
}

pub(super) fn server_tls(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Result<quinn::ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    config
        .transport_config(transport())
        .migration(false)
        .max_incoming(128);
    Ok(config)
}

type Packet = (SocketAddr, Vec<u8>);

#[derive(Debug)]
struct Mux {
    inner: Arc<dyn AsyncUdpSocket>,
    packets: mpsc::Sender<Packet>,
}

fn side_datagram(packet: &[u8]) -> bool {
    packet.starts_with(DatagramMode::Mesh.magic())
        || (packet.len() >= 20 && packet[0] & 0xc0 == 0 && packet[4..8] == [0x21, 0x12, 0xa4, 0x42])
}

fn endpoint_config() -> quinn::EndpointConfig {
    let mut config = quinn::EndpointConfig::default();
    // A stable 0x40 QUIC bit keeps registration and STUN off the QUIC path.
    config.grease_quic_bit(false);
    config
}

impl AsyncUdpSocket for Mux {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }
    fn try_send(&self, transmit: &udp::Transmit<'_>) -> io::Result<()> {
        self.inner.try_send(transmit)
    }
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let count = std::task::ready!(self.inner.poll_recv(cx, bufs, meta))?;
        for (buf, meta) in bufs.iter_mut().zip(meta).take(count) {
            if meta.stride == 0 {
                continue;
            }
            let mut keep = 0;
            // Preserve QUIC datagram boundaries even when the kernel coalesces
            // arrivals. Only copy the small recognized standby/STUN packets.
            for offset in (0..meta.len).step_by(meta.stride) {
                let end = (offset + meta.stride).min(meta.len);
                if side_datagram(&buf[offset..end]) {
                    if end - offset <= MAX_DATAGRAM {
                        let _ = self
                            .packets
                            .try_send((meta.addr, buf[offset..end].to_vec()));
                    }
                } else {
                    if keep != offset {
                        buf.copy_within(offset..end, keep);
                    }
                    keep += end - offset;
                }
            }
            meta.len = keep;
        }
        Poll::Ready(Ok(count))
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }
    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }
    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

pub(super) fn listener(
    bind: SocketAddr,
    tls: quinn::ServerConfig,
) -> Result<(Endpoint, Arc<UdpSocket>, mpsc::Receiver<Packet>)> {
    let udp = crate::listen_socket::udp(bind)?.into_std()?;
    let sender = Arc::new(UdpSocket::from_std(udp.try_clone()?)?);
    let runtime = Arc::new(TokioRuntime);
    let (packets, input) = mpsc::channel(512);
    let socket = Arc::new(Mux {
        inner: runtime.wrap_udp_socket(udp)?,
        packets,
    });
    let endpoint =
        Endpoint::new_with_abstract_socket(endpoint_config(), Some(tls), socket, runtime)?;
    Ok((endpoint, sender, input))
}

/// Owns exactly one short exchange and its endpoint reference.
pub(super) struct Stream {
    _endpoint: Endpoint,
    connection: quinn::Connection,
    send: quinn::SendStream,
    receive: quinn::RecvStream,
}

impl Stream {
    pub(super) async fn dial(point: &Point, endpoint: Option<&Endpoint>) -> Result<Self> {
        point.validate()?;
        let endpoint = match endpoint {
            Some(endpoint) => endpoint.clone(),
            None => {
                let bind = if point.address.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                };
                Endpoint::new(
                    endpoint_config(),
                    None,
                    crate::listen_socket::udp(bind.parse()?)?.into_std()?,
                    Arc::new(TokioRuntime),
                )?
            }
        };
        let connection = endpoint
            .connect_with(client_tls(point)?, point.address, SERVER_NAME)?
            .await
            .context("community QUIC connection failed")?;
        let (send, receive) = connection.open_bi().await?;
        Ok(Self {
            _endpoint: endpoint,
            connection,
            send,
            receive,
        })
    }

    pub(super) async fn accept(endpoint: Endpoint, incoming: quinn::Incoming) -> Result<Self> {
        let connection = incoming.await?;
        let (send, receive) = connection.accept_bi().await?;
        Ok(Self {
            _endpoint: endpoint,
            connection,
            send,
            receive,
        })
    }

    pub(super) fn remote(&self) -> SocketAddr {
        self.connection.remote_address()
    }
}

#[async_trait::async_trait]
impl Wire for Stream {
    async fn send_frame(&mut self, frame: Frame) -> Result<()> {
        let (kind, bytes) = match frame {
            Frame::Control(bytes) => (0, bytes),
            Frame::Payload(bytes) => (1, bytes),
        };
        ensure!(bytes.len() <= MAX_FRAME, "oversize community QUIC frame");
        let size = (bytes.len() as u16).to_be_bytes();
        self.send.write_all(&[kind, size[0], size[1]]).await?;
        self.send.write_all(&bytes).await?;
        Ok(())
    }

    async fn read_frame(&mut self, limit: usize) -> Result<Frame> {
        let mut header = [0; 3];
        self.receive.read_exact(&mut header).await?;
        let size = u16::from_be_bytes([header[1], header[2]]) as usize;
        ensure!(
            size <= limit && header[0] <= 1,
            "invalid community QUIC frame"
        );
        let mut bytes = vec![0; size];
        self.receive.read_exact(&mut bytes).await?;
        match header[0] {
            0 => Ok(Frame::Control(bytes)),
            1 => Ok(Frame::Payload(bytes)),
            _ => bail!("invalid community QUIC frame type"),
        }
    }

    async fn finish(&mut self) {
        // Do not drop the last connection reference with a reply still queued.
        if self.send.finish().is_ok() {
            let _ = timeout(Duration::from_secs(1), self.send.stopped()).await;
        }
    }
}

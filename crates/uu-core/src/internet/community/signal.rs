//! Two bounded end-to-end encrypted messages over an on-demand signal wire.
use super::{random, Node, Token};
use crate::internet::Transport;
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use ring::{aead, hkdf};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::{future::pending, sync::Arc};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{
    tungstenite::{protocol::WebSocketConfig, Message},
    Connector, WebSocketStream,
};
use x25519_dalek::{EphemeralSecret, PublicKey, SharedSecret, StaticSecret};

pub(super) const MAX_FRAME: usize = 32 * 1024;
pub(super) const MAX_CONTROL: usize = 320;
const NONCE_LEN: usize = 12;

pub(super) type Socket = Box<dyn Wire>;

pub(super) enum Frame {
    Control(Vec<u8>),
    Payload(Vec<u8>),
}

#[async_trait::async_trait]
pub(super) trait Wire: Send {
    async fn send_frame(&mut self, frame: Frame) -> Result<()>;
    async fn read_frame(&mut self, limit: usize) -> Result<Frame>;
    async fn finish(&mut self);
}

#[async_trait::async_trait]
impl<S: AsyncRead + AsyncWrite + Unpin + Send> Wire for WebSocketStream<S> {
    async fn send_frame(&mut self, frame: Frame) -> Result<()> {
        let message = match frame {
            Frame::Control(bytes) => Message::Text(String::from_utf8(bytes)?),
            Frame::Payload(bytes) => Message::Binary(bytes),
        };
        self.send(message).await?;
        Ok(())
    }

    async fn read_frame(&mut self, limit: usize) -> Result<Frame> {
        match self.next().await.context("社区信令已关闭")?? {
            Message::Text(text) if text.len() <= limit => Ok(Frame::Control(text.into_bytes())),
            Message::Binary(bytes) if bytes.len() <= limit => Ok(Frame::Payload(bytes)),
            _ => bail!("invalid community signaling frame"),
        }
    }

    async fn finish(&mut self) {
        let _ = self.close(None).await;
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Call { inbox: String },
    Attach { ticket: String, proof: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Ready { ticket: String },
    Offline,
    Busy,
}

pub(super) fn config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_FRAME),
        max_frame_size: Some(MAX_FRAME),
        ..Default::default()
    }
}

pub(super) fn roots(pem: &str) -> Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots.add(cert?)?;
    }
    ensure!(!roots.is_empty(), "社区节点根证书无效");
    Ok(roots)
}

pub(super) async fn open(node: &Node, request: &Request) -> Result<Socket> {
    crate::install_crypto_provider();
    node.address()?;
    let connector = node
        .ca_pem
        .as_deref()
        .map(|pem| {
            Ok::<_, anyhow::Error>(Connector::Rustls(Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(roots(pem)?)
                    .with_no_client_auth(),
            )))
        })
        .transpose()?;
    let (mut socket, _) = tokio_tungstenite::connect_async_tls_with_config(
        node.url.as_str(),
        Some(config()),
        true,
        connector,
    )
    .await
    .context("无法连接社区节点信令")?;
    send_control(&mut socket, request).await?;
    Ok(Box::new(socket))
}

pub(super) async fn send_control(
    socket: &mut (impl Wire + ?Sized),
    value: &impl Serialize,
) -> Result<()> {
    socket
        .send_frame(Frame::Control(serde_json::to_vec(value)?))
        .await
}

pub(super) async fn read_control<T: DeserializeOwned>(
    socket: &mut (impl Wire + ?Sized),
    limit: usize,
) -> Result<T> {
    match socket.read_frame(limit).await? {
        Frame::Control(bytes) => Ok(serde_json::from_slice(&bytes)?),
        _ => bail!("invalid community signaling control message"),
    }
}

pub(super) async fn payload(socket: &mut (impl Wire + ?Sized), minimum: usize) -> Result<Vec<u8>> {
    match socket.read_frame(MAX_FRAME).await? {
        Frame::Payload(bytes) if bytes.len() >= minimum => Ok(bytes),
        _ => bail!("invalid community signaling payload"),
    }
}

struct Cipher {
    offer: aead::LessSafeKey,
    answer: aead::LessSafeKey,
}

impl Cipher {
    fn new(
        secret: SharedSecret,
        viewer: &PublicKey,
        host: &PublicKey,
        ticket: &Token,
    ) -> Result<Self> {
        ensure!(
            secret.was_contributory(),
            "invalid community peer encryption key"
        );
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, ticket).extract(secret.as_bytes());
        let derive = |purpose: &[u8]| {
            let context = [
                b"eclipse-community-signal-v1\0".as_slice(),
                purpose,
                viewer.as_bytes(),
                host.as_bytes(),
            ];
            let okm = prk
                .expand(&context, &aead::CHACHA20_POLY1305)
                .map_err(|_| anyhow!("cannot derive community signaling key"))?;
            Ok::<_, anyhow::Error>(aead::LessSafeKey::new(aead::UnboundKey::from(okm)))
        };
        Ok(Self {
            offer: derive(b"offer")?,
            answer: derive(b"answer")?,
        })
    }
}

fn encrypt(key: &aead::LessSafeKey, body: &Value, prefix: &[u8]) -> Result<Vec<u8>> {
    let nonce = random();
    let mut body = serde_json::to_vec(body)?;
    let tag = key
        .seal_in_place_separate_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut body,
        )
        .map_err(|_| anyhow!("cannot encrypt community signaling"))?;
    ensure!(
        prefix.len() + NONCE_LEN + body.len() + tag.as_ref().len() <= MAX_FRAME,
        "社区直连协商信息过大"
    );
    Ok([prefix, &nonce, &body, tag.as_ref()].concat())
}

fn decrypt(key: &aead::LessSafeKey, bytes: &mut [u8]) -> Result<Value> {
    let (nonce, body) = bytes
        .split_at_mut_checked(NONCE_LEN)
        .context("invalid community signaling nonce")?;
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce)
        .map_err(|_| anyhow!("invalid community signaling nonce"))?;
    let open = key
        .open_in_place(nonce, aead::Aad::empty(), body)
        .map_err(|_| anyhow!("社区直连协商验证失败"))?;
    Ok(serde_json::from_slice(open)?)
}

enum Side {
    Viewer {
        public_key: PublicKey,
        cipher: Cipher,
        sent_offer: bool,
    },
    Receiving {
        secret: Arc<StaticSecret>,
    },
    Answering(Cipher),
}

pub(super) struct Link {
    socket: Option<Socket>,
    ticket: Token,
    side: Side,
}

impl Link {
    pub(super) fn viewer(socket: Socket, ticket: Token, host: PublicKey) -> Result<Self> {
        let secret = EphemeralSecret::random_from_rng(rand::rngs::OsRng);
        let public_key = PublicKey::from(&secret);
        let cipher = Cipher::new(secret.diffie_hellman(&host), &public_key, &host, &ticket)?;
        Ok(Self {
            socket: Some(socket),
            ticket,
            side: Side::Viewer {
                public_key,
                cipher,
                sent_offer: false,
            },
        })
    }

    pub(super) fn host(socket: Socket, ticket: Token, secret: Arc<StaticSecret>) -> Self {
        Self {
            socket: Some(socket),
            ticket,
            side: Side::Receiving { secret },
        }
    }
}

#[async_trait::async_trait]
impl Transport for Link {
    async fn send(&mut self, value: Value) -> Result<()> {
        let socket = self
            .socket
            .as_mut()
            .context("community signaling already completed")?;
        match &mut self.side {
            Side::Viewer {
                public_key,
                cipher,
                sent_offer,
            } if !*sent_offer => {
                let offer = encrypt(&cipher.offer, &value, public_key.as_bytes())?;
                socket.send_frame(Frame::Payload(offer)).await?;
                *sent_offer = true;
            }
            Side::Answering(cipher) => {
                let answer = encrypt(&cipher.answer, &value, &[])?;
                socket.send_frame(Frame::Payload(answer)).await?;
                socket.finish().await;
                self.socket.take();
            }
            _ => bail!("unexpected community signaling send"),
        }
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value> {
        let Some(socket) = &mut self.socket else {
            // The provider stays silent after setup. The direct data channel
            // owns subsequent negotiation and detects its own disconnect.
            return pending().await;
        };
        match &self.side {
            Side::Viewer {
                cipher,
                sent_offer: true,
                ..
            } => {
                let mut answer = payload(&mut **socket, MIN_ANSWER).await?;
                let value = decrypt(&cipher.answer, &mut answer)?;
                self.socket.take();
                Ok(value)
            }
            Side::Receiving { secret } => {
                let mut offer = payload(&mut **socket, MIN_OFFER).await?;
                let (key, body) = offer.split_at_mut(32);
                let viewer = PublicKey::from(<[u8; 32]>::try_from(&*key)?);
                let host = PublicKey::from(&**secret);
                let cipher =
                    Cipher::new(secret.diffie_hellman(&viewer), &viewer, &host, &self.ticket)?;
                let value = decrypt(&cipher.offer, body)?;
                self.side = Side::Answering(cipher);
                Ok(value)
            }
            _ => bail!("unexpected community signaling receive"),
        }
    }

    async fn close(&mut self) {
        self.socket.take();
    }
}

pub(super) const MIN_ANSWER: usize = NONCE_LEN + 16;
pub(super) const MIN_OFFER: usize = 32 + MIN_ANSWER;

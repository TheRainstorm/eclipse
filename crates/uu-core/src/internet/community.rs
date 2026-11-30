//! Account-free rendezvous. An idle host only renews a UDP lease. A call
//! has a short TLS signaling exchange, then uses the existing direct peer.
use crate::device_trust::{PublicDevice, TrustStore};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc, time::Duration};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub mod bootstrap;
mod client;
pub mod mesh;
pub mod server;
mod signal;

pub(crate) use client::{join, Listener};

pub const MAX_NODES: usize = 3;
pub const DEFAULT_UDP_PORT: u16 = 3478;
pub const SIGNAL_PATH: &str = "/v1/community";
const MAX_CODE: usize = 16 * 1024;
const MAX_CA: usize = 2048;
const NODE_PREFIX: &str = "eclipse-community-node-v1:";
const DEVICE_PREFIX: &str = "eclipse-community-device-v1:";
const MESH_DEVICE_PREFIX: &str = "eclipse-community-device-v2:";
const REGISTER_DOMAIN: &[u8] = b"eclipse-community-register-v1\0";
const ATTACH_DOMAIN: &[u8] = b"eclipse-community-attach-v1\0";
const LEASE: Duration = Duration::from_secs(80);
const RENEW: Duration = Duration::from_secs(25);
const INBOX_LEN: usize = 32;
const TOKEN_LEN: usize = 16;
type Inbox = [u8; INBOX_LEN];
type Token = [u8; TOKEN_LEN];
type Proof = [u8; 64];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub url: String,
    pub udp_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem: Option<String>,
}

impl Node {
    pub fn new(address: &str, udp_port: u16, ca_pem: Option<String>) -> Result<Self> {
        let mut url = url::Url::parse(address.trim()).context("社区节点需要有效的 WSS 地址")?;
        if matches!(url.path(), "" | "/") {
            url.set_path(SIGNAL_PATH);
        }
        let value = Self {
            url: url.into(),
            udp_port,
            ca_pem,
        };
        value.validate()?;
        Ok(value)
    }

    fn address(&self) -> Result<url::Url> {
        ensure!(
            self.url.len() <= 384 && self.udp_port != 0,
            "社区节点地址或 UDP 端口无效"
        );
        let url = url::Url::parse(&self.url)?;
        ensure!(
            url.scheme() == "wss"
                && url.host().is_some()
                && url.port() != Some(0)
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == SIGNAL_PATH
                && url.query().is_none()
                && url.fragment().is_none(),
            "社区节点需要不含凭据的 WSS 地址"
        );
        Ok(url)
    }

    pub fn validate(&self) -> Result<()> {
        self.address()?;
        if let Some(pem) = &self.ca_pem {
            ensure!(pem.len() <= MAX_CA, "社区节点 CA 证书过大");
            signal::roots(pem)?;
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        encode(NODE_PREFIX, self)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.starts_with("wss://") {
            return Self::new(text, DEFAULT_UDP_PORT, None);
        }
        let node: Self = decode(NODE_PREFIX, text)?;
        node.validate()?;
        Ok(node)
    }

    fn host(&self) -> Result<String> {
        let url = self.address()?;
        Ok(match url.host().context("社区节点缺少主机名")? {
            url::Host::Domain(name) => name.to_owned(),
            url::Host::Ipv4(ip) => ip.to_string(),
            url::Host::Ipv6(ip) => ip.to_string(),
        })
    }

    fn ice(&self) -> Result<crate::direct_ice::InternetIce> {
        let url = self.address()?;
        let host = url.host_str().context("社区节点缺少 STUN 主机名")?;
        crate::direct_ice::InternetIce::new(vec![format!("stun:{host}:{}", self.udp_port)])?
            .with_path(super::PathPolicy::DirectOnly)
    }
}

pub fn validate_nodes(nodes: &[Node]) -> Result<()> {
    ensure!(nodes.len() <= MAX_NODES, "最多配置三个社区节点");
    let mut unique = HashSet::new();
    for node in nodes {
        node.validate()?;
        ensure!(unique.insert((&node.url, node.udp_port)), "社区节点重复");
    }
    Ok(())
}

/// Manual entry points and the profile's YAML seed this lookup. Live device
/// registrations belong only to the recipients' elected rendezvous nodes.
pub(crate) fn configured_seeds(config: &crate::Config, manual: &[mesh::Point]) -> Result<Vec<mesh::Point>> {
    mesh::validate_points(manual)?;
    let mut seeds = manual.to_vec();
    for point in bootstrap::load(config)? {
        if !seeds.iter().any(|old| old.id() == point.id()) { seeds.push(point); }
    }
    Ok(seeds)
}

pub fn community_mesh_contact(config: &crate::Config, access: &crate::shared_host::Access,
                              sharing: &crate::device_book::Sharing) -> Result<String> {
    ensure!(sharing.mesh_enabled(), "请先启用社区网络");
    access.begin_mesh_pairing(&configured_seeds(config, &sharing.community_mesh)?)
}
/// A private contact address and a pinned device identity. Access is granted
/// independently by the existing on-device pairing and permission checks.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contact {
    pub device: PublicDevice,
    pub inbox: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<Node>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mesh: Vec<mesh::Point>,
    encryption_key: String,
    proof: String,
}

impl Contact {
    pub fn create(store: &TrustStore, name: &str, nodes: &[Node]) -> Result<Self> {
        validate_nodes(nodes)?;
        ensure!(!nodes.is_empty(), "请先启用一个社区节点");
        Self::signed(store, name, nodes.to_vec(), vec![])
    }

    pub fn create_mesh(store: &TrustStore, name: &str, hints: &[mesh::Point]) -> Result<Self> {
        mesh::validate_points(hints)?;
        ensure!(!hints.is_empty(), "请先启用一个社区网络入口");
        Self::signed(store, name, vec![], hints.to_vec())
    }

    fn signed(
        store: &TrustStore,
        name: &str,
        nodes: Vec<Node>,
        mesh: Vec<mesh::Point>,
    ) -> Result<Self> {
        let identity = Identity::open(store)?;
        let mut contact = Self {
            device: store.card(name),
            inbox: hex::encode(identity.inbox),
            nodes,
            mesh,
            encryption_key: hex::encode(PublicKey::from(&*identity.seal).as_bytes()),
            proof: String::new(),
        };
        contact.proof = store.sign(&contact.binding()?);
        Ok(contact)
    }

    fn binding(&self) -> Result<Vec<u8>> {
        if self.is_mesh() {
            return Ok(serde_json::to_vec(&(
                "eclipse-community-contact-v2",
                &self.device,
                &self.inbox,
                &self.encryption_key,
            ))?);
        }
        Ok(serde_json::to_vec(&(
            "eclipse-community-contact-v1",
            &self.device,
            &self.inbox,
            &self.encryption_key,
            &self.nodes,
        ))?)
    }

    pub(crate) fn validate_fields(&self) -> Result<()> {
        self.device.validate()?;
        ensure!(
            unhex::<32>(&self.inbox)? != [0; 32] && unhex::<32>(&self.encryption_key)? != [0; 32],
            "社区设备地址无效"
        );
        unhex::<64>(&self.proof)?;
        ensure!(
            self.nodes.is_empty() != self.mesh.is_empty(),
            "社区设备码必须包含同一种节点"
        );
        validate_nodes(&self.nodes)?;
        mesh::validate_points(&self.mesh)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_fields()?;
        self.device.verify(&self.binding()?, &self.proof)
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        encode(self.prefix(), self)
    }

    pub fn parse(code: &str) -> Result<Self> {
        let code = code.trim();
        let prefix = if code.starts_with(MESH_DEVICE_PREFIX) {
            MESH_DEVICE_PREFIX
        } else {
            DEVICE_PREFIX
        };
        let contact: Self = decode(prefix, code)?;
        contact.validate()?;
        ensure!(contact.prefix() == prefix, "社区设备码类型或版本无效");
        Ok(contact)
    }

    pub fn is_mesh(&self) -> bool {
        !self.mesh.is_empty()
    }

    fn prefix(&self) -> &'static str {
        if self.is_mesh() {
            MESH_DEVICE_PREFIX
        } else {
            DEVICE_PREFIX
        }
    }
}

fn encode(prefix: &str, value: &impl Serialize) -> Result<String> {
    let value = URL_SAFE_NO_PAD.encode(serde_json::to_vec(value)?);
    ensure!(value.len() + prefix.len() <= MAX_CODE, "社区连接码过长");
    Ok(format!("{prefix}{value}"))
}

fn decode<T: serde::de::DeserializeOwned>(prefix: &str, value: &str) -> Result<T> {
    ensure!(value.len() <= MAX_CODE, "社区连接码过长");
    let raw = value
        .strip_prefix(prefix)
        .context("社区连接码类型或版本无效")?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(raw)?).context("社区连接码内容无效")
}

struct Identity {
    sign: Ed25519KeyPair,
    inbox: Inbox,
    seal: Arc<StaticSecret>,
}

impl Identity {
    fn open(store: &TrustStore) -> Result<Self> {
        let dir = store.directory();
        let _lock = TrustStore::lock_at(dir)?;
        let path = dir.join("community-identity-v1.key");
        if !path.try_exists()? {
            let mut seeds = Zeroizing::new([0_u8; 64]);
            rand::rngs::OsRng.fill_bytes(seeds.as_mut());
            crate::private_file::write_atomic(&path, seeds.as_slice())?;
        }
        let seeds = crate::device_trust::read_private(&path)?;
        ensure!(
            seeds.len() == 64,
            "社区节点的本机身份文件无效，原文件已保留"
        );
        let sign = Ed25519KeyPair::from_seed_unchecked(&seeds[..32])
            .map_err(|_| anyhow::anyhow!("无法读取社区收件身份"))?;
        let inbox = sign.public_key().as_ref().try_into().unwrap();
        let seed: [u8; 32] = seeds[32..].try_into().unwrap();
        Ok(Self {
            inbox,
            sign,
            seal: Arc::new(StaticSecret::from(seed)),
        })
    }

    fn proof(&self, domain: &[u8], token: &Token) -> Proof {
        self.sign
            .sign(&proof_message(domain, token))
            .as_ref()
            .try_into()
            .unwrap()
    }
}

fn proof_message(domain: &[u8], token: &Token) -> Vec<u8> {
    [domain, token].concat()
}

fn verify(inbox: &Inbox, domain: &[u8], token: &Token, proof: &Proof) -> bool {
    signature::UnparsedPublicKey::new(&signature::ED25519, inbox)
        .verify(&proof_message(domain, token), proof)
        .is_ok()
}

fn random<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    rand::rngs::OsRng.fill_bytes(&mut out);
    out
}

fn unhex<const N: usize>(value: &str) -> Result<[u8; N]> {
    let mut out = [0; N];
    hex::decode_to_slice(value, &mut out).context("社区信令标识格式无效")?;
    Ok(out)
}

const MAX_DATAGRAM: usize = 256;

#[derive(Clone, Copy)]
enum DatagramMode {
    Legacy,
    Mesh,
}

impl DatagramMode {
    fn magic(self) -> &'static [u8] {
        match self {
            Self::Legacy => b"ECR\x01",
            // Keep both high bits clear to stay disjoint from QUIC headers.
            Self::Mesh => b"\x15EC\x02",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Datagram {
    Renew {
        inbox: Inbox,
        lease: Token,
    },
    Register {
        inbox: Inbox,
        cookie: Token,
        proof: Proof,
    },
    Challenge(Token),
    Registered(Token),
    Ring {
        lease: Token,
        ticket: Token,
    },
}

impl Datagram {
    fn bytes(self, mode: DatagramMode) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(117);
        bytes.extend_from_slice(mode.magic());
        match self {
            Self::Renew { inbox, lease } => {
                bytes.push(1);
                bytes.extend(inbox);
                bytes.extend(lease);
            }
            Self::Register {
                inbox,
                cookie,
                proof,
            } => {
                bytes.push(2);
                bytes.extend(inbox);
                bytes.extend(cookie);
                bytes.extend(proof);
            }
            Self::Challenge(cookie) => {
                bytes.push(3);
                bytes.extend(cookie);
            }
            Self::Registered(lease) => {
                bytes.push(4);
                bytes.extend(lease);
            }
            Self::Ring { lease, ticket } => {
                bytes.push(5);
                bytes.extend(lease);
                bytes.extend(ticket);
            }
        }
        bytes
    }

    fn parse(bytes: &[u8], mode: DatagramMode) -> Option<Self> {
        let (&kind, body) = bytes.strip_prefix(mode.magic())?.split_first()?;
        match kind {
            1 if body.len() == 48 => Some(Self::Renew {
                inbox: body[..32].try_into().ok()?,
                lease: body[32..].try_into().ok()?,
            }),
            2 if body.len() == 112 => Some(Self::Register {
                inbox: body[..32].try_into().ok()?,
                cookie: body[32..48].try_into().ok()?,
                proof: body[48..].try_into().ok()?,
            }),
            3 => Some(Self::Challenge(body.try_into().ok()?)),
            4 => Some(Self::Registered(body.try_into().ok()?)),
            5 if body.len() == 32 => Some(Self::Ring {
                lease: body[..16].try_into().ok()?,
                ticket: body[16..].try_into().ok()?,
            }),
            _ => None,
        }
    }
}

//! A community node is a pinned UDP endpoint, independent of device identity.
//! Peers exchange only signed, expiring node hints, not device registrations.
use super::{decode, encode, unhex, MAX_NODES};
use anyhow::{ensure, Context, Result};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

mod discovery;
mod node;
mod quic;
mod routing;
#[cfg(test)]
mod tests;

pub(super) use discovery::{find_nodes, merge, refresh, remembered, scoped_cache};
pub use node::{serve, Config};
pub(super) use routing::rendezvous_target;

pub(crate) fn contact_hints(directory: &Path, seeds: &[Point]) -> Vec<Point> {
    merge(
        discovery::scoped_cache(directory, seeds)
            .into_iter()
            .chain(seeds.iter().cloned()),
        MAX_NODES,
    )
}

pub(super) async fn open(
    point: &Point,
    request: &super::signal::Request,
) -> Result<super::signal::Socket> {
    let mut wire = quic::Stream::dial(point, None).await?;
    super::signal::send_control(&mut wire, request).await?;
    Ok(Box::new(wire))
}

const NODE_CODE: &str = "eclipse-community-node-v2:";
const ANNOUNCE: &[u8] = b"eclipse-community-peer-v2\0";
const RECORD_SECONDS: u64 = 120;
const MAX_HINTS: usize = 8;
const MAX_PEERS: usize = 24;
const MAX_DISCOVERY: usize = 8 * 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub address: SocketAddr,
    key: String,
    certificate: String,
}

impl Point {
    pub fn parse(code: &str) -> Result<Self> {
        let point: Self = decode(NODE_CODE, code.trim())?;
        point.validate()?;
        Ok(point)
    }

    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        encode(NODE_CODE, self)
    }

    pub fn validate(&self) -> Result<()> {
        let key = unhex::<32>(&self.key)?;
        let certificate = unhex::<32>(&self.certificate)?;
        ensure!(
            key != [0; 32]
                && self.key == hex::encode(key)
                && certificate != [0; 32]
                && self.certificate == hex::encode(certificate)
                && reachable_address(self.address),
            "社区网络节点地址或身份无效"
        );
        Ok(())
    }

    pub(super) fn id(&self) -> &str {
        &self.key
    }

    pub(super) fn ice(&self) -> Result<crate::direct_ice::InternetIce> {
        crate::direct_ice::InternetIce::new(vec![format!("stun:{}", self.address)])?
            .with_path(crate::internet::PathPolicy::DirectOnly)
    }
}

pub fn validate_points(points: &[Point]) -> Result<()> {
    ensure!(points.len() <= MAX_NODES, "最多配置三个社区网络入口");
    let mut keys = HashSet::new();
    for point in points {
        point.validate()?;
        ensure!(keys.insert(point.id()), "社区网络节点重复");
    }
    Ok(())
}

fn reachable_address(address: SocketAddr) -> bool {
    let ip = address.ip();
    address.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && match address {
            SocketAddr::V4(addr) => {
                !addr.ip().is_broadcast()
                    && addr.ip().octets()[0] != 0
                    && addr.ip().octets()[0] < 240
            }
            SocketAddr::V6(addr) => {
                addr.ip().to_ipv4_mapped().is_none()
                    && addr.scope_id() == 0
                    && (addr.ip().is_loopback() || addr.ip().segments()[..6] != [0; 6])
            }
        }
}

/// A public introducer cannot turn community lookup into access to a local
/// address. Explicitly configured LAN and loopback nodes remain usable.
fn public_hint(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            crate::direct_ice::is_public_ipv4(ip) && ip.octets()[..3] != [192, 88, 99]
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            // Only ordinary global unicast. Transition prefixes can embed an
            // address outside the public scope of the peer that vouched for it.
            s[0] & 0xe000 == 0x2000
                && s[0] != 0x2002
                && !(s[0] == 0x2001 && (s[1] < 0x0200 || s[1] == 0x0db8))
                && !(s[0] == 0x3fff && s[1] & 0xf000 == 0)
        }
    }
}

fn same_or_public(introducer: SocketAddr, target: SocketAddr) -> bool {
    if !reachable_address(target) {
        return false;
    }
    let (origin, target) = (introducer.ip(), target.ip());
    if public_hint(target) || origin == target {
        return true;
    }
    // Explicit private bootstrap is supported on its own LAN. Never cross
    // private subnets (or the loopback boundary) on the strength of a hint.
    match (origin, target) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            a.is_private() && b.is_private() && a.octets()[..3] == b.octets()[..3]
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            a.is_unique_local() && b.is_unique_local() && a.segments()[..4] == b.segments()[..4]
        }
        _ => false,
    }
}

pub(in crate::internet::community) fn admissible_hint(configured: &[Point], point: &Point) -> bool {
    point.validate().is_ok()
        && (public_hint(point.address.ip())
            || configured
                .iter()
                .any(|seed| same_or_public(seed.address, point.address)))
}

fn unix_now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    point: Point,
    expires: u64,
    signature: String,
}

impl Record {
    fn body(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(&self.point, self.expires))?)
    }

    fn verify(&self, now: u64) -> Result<()> {
        self.point.validate()?;
        ensure!(
            self.expires > now && self.expires - now <= 2 * RECORD_SECONDS,
            "expired or future community node advertisement"
        );
        signature::verify(&self.point.key, &self.body()?, &self.signature)
    }
}

mod signature {
    use super::*;
    pub(super) fn verify(key: &str, body: &[u8], signature: &str) -> Result<()> {
        verify_domain(key, ANNOUNCE, body, signature)
    }
    pub(super) fn verify_domain(
        key: &str,
        domain: &[u8],
        body: &[u8],
        signature: &str,
    ) -> Result<()> {
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, unhex::<32>(key)?)
            .verify(&[domain, body].concat(), &unhex::<64>(signature)?)
            .map_err(|_| anyhow::anyhow!("invalid community node signature"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    private_key: Zeroizing<String>,
    certificate: String,
}

struct Identity {
    sign: Ed25519KeyPair,
    pkcs8: Zeroizing<Vec<u8>>,
    certificate: Vec<u8>,
}

impl Identity {
    fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let _lock = crate::device_trust::TrustStore::lock_at(directory)?;
        let path = directory.join("community-node-v2.json");
        if !path.try_exists()? {
            let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
            let certificate =
                rcgen::CertificateParams::new(vec![quic::SERVER_NAME.into()])?.self_signed(&key)?;
            let key = Zeroizing::new(key.serialize_der());
            let file = KeyFile {
                private_key: Zeroizing::new(hex::encode(&*key)),
                certificate: hex::encode(certificate.der()),
            };
            let bytes = Zeroizing::new(serde_json::to_vec(&file)?);
            crate::private_file::write_atomic(&path, &bytes)?;
        }
        let bytes = crate::device_trust::read_private(&path)?;
        let file: KeyFile =
            serde_json::from_slice(&bytes).context("invalid saved community node key")?;
        let pkcs8 = Zeroizing::new(hex::decode(&*file.private_key)?);
        let sign = Ed25519KeyPair::from_pkcs8(&pkcs8)
            .map_err(|_| anyhow::anyhow!("invalid saved community node signing key"))?;
        Ok(Self {
            sign,
            pkcs8,
            certificate: hex::decode(file.certificate)?,
        })
    }

    fn point(&self, address: SocketAddr) -> Result<Point> {
        let value = Point {
            address,
            key: hex::encode(self.sign.public_key().as_ref()),
            certificate: hex::encode(Sha256::digest(&self.certificate)),
        };
        value.validate()?;
        Ok(value)
    }

    fn record(&self, point: Point) -> Result<Record> {
        let mut record = Record {
            point,
            expires: unix_now()? + RECORD_SECONDS,
            signature: String::new(),
        };
        record.signature = hex::encode(
            self.sign
                .sign(&[ANNOUNCE, &record.body()?].concat())
                .as_ref(),
        );
        Ok(record)
    }

    fn tls(&self) -> Result<quinn::ServerConfig> {
        quic::server_tls(
            CertificateDer::from(self.certificate.clone()),
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.pkcs8.to_vec())),
        )
    }
}

/// Export a first-contact hint. The public address must match the UDP
/// endpoint other users can actually reach, not merely a local bind address.
pub fn code(directory: &Path, address: SocketAddr) -> Result<String> {
    Identity::open(directory)?.point(address)?.encode()
}

/// `None` means the pinned endpoint proved v2 discovery only. `Some` contains
/// the responding FIND_NODE peer's independently reverified neighbors.
pub async fn probe_routing(point: &Point) -> Result<Option<Vec<Point>>> {
    discovery::probe_routing(point).await
}

pub async fn probe(point: &Point) -> Result<SocketAddr> {
    point.validate()?;
    let bind = if point.address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    }
    .parse()?;
    let url = format!("stun:{}", point.address);
    let (_, report) = tokio::try_join!(
        discovery::find_at(point, None, rand::random(), None),
        crate::internet::nat::probe(vec![url], bind)
    )?;
    report
        .observations
        .into_iter()
        .find_map(|item| item.mapped)
        .context("community node did not answer STUN")
}

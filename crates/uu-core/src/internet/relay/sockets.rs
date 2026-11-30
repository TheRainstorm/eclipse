use super::*;
use async_trait::async_trait;
use rand::Rng;
use std::{any::Any, io, net::Ipv4Addr};
use tokio::sync::OwnedSemaphorePermit;
use webrtc::{
    turn::relay::RelayAddressGenerator,
    util::{self, Conn},
};

struct PeerPolicy {
    public: Ipv4Addr,
    // Same-server relay pairs can communicate over local UDP. Only an actual
    // bound allocation of the same signaling session is eligible.
    local: Ipv4Addr,
    subnets: Vec<(u32, u32)>,
    ports: Mutex<HashMap<u16, (Weak<Lease>, Weak<UdpSocket>)>>,
}
impl PeerPolicy {
    fn new(public: Ipv4Addr, bind: Ipv4Addr) -> Result<Self> {
        let subnets = if_addrs::get_if_addrs()?
            .into_iter()
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(a) => Some((u32::from(a.ip), u32::from(a.netmask))),
                _ => None,
            })
            .collect();
        Ok(Self {
            public,
            local: if bind.is_unspecified() {
                Ipv4Addr::LOCALHOST
            } else {
                bind
            },
            subnets,
            ports: Mutex::default(),
        })
    }
    fn peer_socket(&self, port: u16, lease: &Arc<Lease>) -> Option<Arc<UdpSocket>> {
        let ports = self.ports.lock().unwrap();
        let (owner, raw) = ports.get(&port)?;
        if !Arc::ptr_eq(&owner.upgrade()?, lease) {
            return None;
        }
        raw.upgrade()
    }
    fn public_peer(&self, ip: Ipv4Addr) -> bool {
        let raw = u32::from(ip);
        crate::direct_ice::is_public_ipv4(ip)
            && ip != self.public
            && !self
                .subnets
                .iter()
                .any(|(own, mask)| (own & mask) == (raw & mask))
            // Deprecated 6to4 relay space and the Azure host platform VIP.
            && !matches!(ip.octets(), [192, 88, 99, _] | [168, 63, 129, 16])
    }
    fn target(
        &self,
        addr: SocketAddr,
        lease: &Arc<Lease>,
    ) -> Option<(SocketAddr, Option<Arc<UdpSocket>>)> {
        let IpAddr::V4(ip) = addr.ip() else {
            return None;
        };
        if ip == self.public {
            // Keep the approved socket bound through send_to; its port cannot
            // be recycled for an unrelated local service during the send.
            let socket = self.peer_socket(addr.port(), lease)?;
            Some((
                SocketAddr::new(self.local.into(), addr.port()),
                Some(socket),
            ))
        } else {
            self.public_peer(ip).then_some((addr, None))
        }
    }
    fn source(&self, addr: SocketAddr, lease: &Arc<Lease>) -> Option<SocketAddr> {
        let IpAddr::V4(ip) = addr.ip() else {
            return None;
        };
        if ip == self.local && self.peer_socket(addr.port(), lease).is_some() {
            Some(SocketAddr::new(self.public.into(), addr.port()))
        } else {
            self.public_peer(ip).then_some(addr)
        }
    }
}

enum Purpose {
    Listener {
        requests: Arc<Semaphore>,
        in_progress: Mutex<Option<OwnedSemaphorePermit>>,
        auth: Arc<Auth>,
        _release: tokio::sync::watch::Sender<()>,
    },
    Allocation {
        lease: Arc<Lease>,
        policy: Arc<PeerPolicy>,
        port: u16,
    },
}
pub(super) struct Socket {
    raw: Arc<UdpSocket>,
    purpose: Purpose,
}
impl Socket {
    pub(super) fn listener(
        raw: UdpSocket,
        requests: Arc<Semaphore>,
        auth: Arc<Auth>,
        release: tokio::sync::watch::Sender<()>,
    ) -> Self {
        Self {
            raw: Arc::new(raw),
            purpose: Purpose::Listener {
                requests,
                in_progress: Mutex::new(None),
                auth,
                _release: release,
            },
        }
    }
}
impl Drop for Socket {
    fn drop(&mut self) {
        if let Purpose::Allocation { policy, port, .. } = &self.purpose {
            policy.ports.lock().unwrap().remove(port);
        }
    }
}
#[async_trait]
impl Conn for Socket {
    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        match &self.purpose {
            Purpose::Listener {
                requests,
                in_progress,
                auth,
                ..
            } => {
                // Entry here marks the previous request fully dispatched,
                // including publication of any newly created allocation.
                in_progress.lock().unwrap().take();
                let packet = self.raw.recv_from(buf).await?;
                // Only an Allocate request can race revocation by publishing
                // a new allocation. Media and binding checks need no gate.
                if packet.0 < 20 || buf[..2] != [0, 3] {
                    return Ok(packet);
                }
                let permit = requests
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| util::Error::ErrUseClosedNetworkConn)?;
                *auth.current.lock().unwrap() = Weak::new();
                // The generator is also used to choose a free even port before
                // allocation. Restrict that search itself to even slots so
                // exhaustion is reported even if only odd slots are free.
                let even = {
                    let mut message = webrtc::stun::message::Message {
                        raw: buf[..packet.0].to_vec(),
                        ..Default::default()
                    };
                    message.decode().is_ok()
                        && message.contains(webrtc::stun::attributes::ATTR_EVEN_PORT)
                };
                auth.even.store(even, Ordering::Relaxed);
                *in_progress.lock().unwrap() = Some(permit);
                Ok(packet)
            }
            Purpose::Allocation { lease, policy, .. } => loop {
                let (len, src) = self.raw.recv_from(buf).await?;
                if lease.active() {
                    if let Some(src) = policy.source(src, lease) {
                        return Ok((len, src));
                    }
                }
            },
        }
    }
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> util::Result<usize> {
        let Purpose::Allocation { lease, policy, .. } = &self.purpose else {
            return Ok(self.raw.send_to(buf, addr).await?);
        };
        let (dest, _local_binding) = policy
            .target(addr, lease)
            .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))?;
        loop {
            self.raw.writable().await?;
            if !lease.active() {
                return Err(util::Error::ErrUseClosedNetworkConn);
            }
            match self.raw.try_send_to(buf, dest) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                r => return Ok(r?),
            }
        }
    }
    // The server always uses unconnected UDP; connected-mode writes could
    // bypass the per-datagram policy above and are deliberately unsupported.
    async fn connect(&self, _addr: SocketAddr) -> util::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    async fn send(&self, _buf: &[u8]) -> util::Result<usize> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    async fn recv(&self, _buf: &mut [u8]) -> util::Result<usize> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(self.raw.local_addr()?)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> util::Result<()> {
        Ok(())
    }
    fn as_any(&self) -> &(dyn Any + Send + Sync) {
        self
    }
}

pub(super) struct Generator {
    bind: IpAddr,
    first: u16,
    last: u16,
    auth: Arc<Auth>,
    policy: Arc<PeerPolicy>,
}
impl Generator {
    pub(super) fn new(config: &Config, public: Ipv4Addr, auth: Arc<Auth>) -> Result<Self> {
        let IpAddr::V4(bind) = config.bind.ip() else {
            anyhow::bail!("TURN requires IPv4")
        };
        Ok(Self {
            bind: bind.into(),
            first: config.min_port,
            last: config.max_port,
            auth,
            policy: Arc::new(PeerPolicy::new(public, bind)?),
        })
    }
}
#[async_trait]
impl RelayAddressGenerator for Generator {
    fn validate(&self) -> Result<(), turn::Error> {
        Ok(())
    }
    async fn allocate_conn(
        &self,
        use_ipv4: bool,
        requested_port: u16,
    ) -> Result<(Arc<dyn Conn + Send + Sync>, SocketAddr), turn::Error> {
        if !use_ipv4 || (requested_port != 0 && !(self.first..=self.last).contains(&requested_port))
        {
            return Err(turn::Error::ErrRelayAddressInvalid);
        }
        let lease = self
            .auth
            .current
            .lock()
            .unwrap()
            .upgrade()
            .filter(|l| l.active())
            .ok_or(turn::Error::ErrNoSuchUser)?;
        let (first, count) = if requested_port != 0 {
            (requested_port, 1)
        } else {
            (self.first, u32::from(self.last) - u32::from(self.first) + 1)
        };
        let start = rand::thread_rng().gen_range(0..count);
        for offset in 0..count {
            let port = (u32::from(first) + (start + offset) % count) as u16;
            if requested_port == 0 && self.auth.even.load(Ordering::Relaxed) && port % 2 != 0 {
                continue;
            }
            let raw = match UdpSocket::bind((self.bind, port)).await {
                Ok(s) => s,
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
                Err(e) => return Err(e.into()),
            };
            let raw = Arc::new(raw);
            self.policy
                .ports
                .lock()
                .unwrap()
                .insert(port, (Arc::downgrade(&lease), Arc::downgrade(&raw)));
            let conn = Socket {
                raw,
                purpose: Purpose::Allocation {
                    policy: self.policy.clone(),
                    lease,
                    port,
                },
            };
            return Ok((
                Arc::new(conn),
                SocketAddr::new(self.policy.public.into(), port),
            ));
        }
        Err(turn::Error::ErrMaxRetriesExceeded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn allow_external_unicast_and_deny_internal_or_non_routable_peers() {
        let policy = PeerPolicy {
            public: Ipv4Addr::new(1, 2, 3, 4),
            local: Ipv4Addr::LOCALHOST,
            subnets: vec![(u32::from(Ipv4Addr::new(9, 8, 7, 6)), 0xffff_ff00)],
            ports: Mutex::default(),
        };
        let lease = Arc::new(Lease(AtomicBool::new(true)));
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "172.20.0.1",
            "192.168.1.1",
            "100.100.100.200",
            "169.254.169.254",
            "127.1.2.3",
            "168.63.129.16",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "9.8.7.255",
            "1.2.3.4",
            "::1",
            "::ffff:127.0.0.1",
        ] {
            let addr = SocketAddr::new(ip.parse().unwrap(), 4567);
            assert!(
                policy.target(addr, &lease).is_none() && policy.source(addr, &lease).is_none(),
                "{ip}"
            );
        }
        let external = "1.1.1.1:4567".parse().unwrap();
        assert_eq!(policy.target(external, &lease).unwrap().0, external);
        assert_eq!(policy.source(external, &lease), Some(external));
    }
}

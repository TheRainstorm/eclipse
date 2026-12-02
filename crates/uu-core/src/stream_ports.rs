//! Native UDP range policy. The OS bind decides ownership across processes.
use std::{io, net::{IpAddr, SocketAddr}};
use rand::Rng;
use serde::{Deserialize, Serialize};

pub const FIRST: u16 = 49000;
pub const LAST: u16 = 49009;
pub const RANGE: &str = "49000-49009";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpRange {
    pub first: u16,
    pub last: u16,
}

impl Default for UdpRange {
    fn default() -> Self {
        Self { first: FIRST, last: LAST }
    }
}

impl UdpRange {
    pub const ACCOUNT_TRIAL: Self = Self { first: 49010, last: 49109 };

    pub fn validate(self) -> io::Result<()> {
        if self.first == 0 || self.first > self.last {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                uu_i18n::text("UDP 端口范围须从较小的非零端口开始")));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UdpPorts {
    pub ip: UdpRange,
    /// Missing on older profiles, where both routes share the fixed range.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<UdpRange>,
}

impl UdpPorts {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn account_range(self) -> UdpRange {
        self.account.unwrap_or(self.ip)
    }

    pub fn validate(self) -> io::Result<()> {
        self.ip.validate()?;
        if let Some(account) = self.account {
            account.validate()?;
            if account.first <= self.ip.last && self.ip.first <= account.last {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    uu_i18n::text("账号和 IP 直连的独立 UDP 范围不能重叠")));
            }
        }
        Ok(())
    }
}

fn allocate<T>(range: UdpRange, mut bind: impl FnMut(u16) -> io::Result<T>) -> io::Result<T> {
    range.validate()?;
    let (first, last) = (u32::from(range.first), u32::from(range.last));
    let count = last - first + 1;
    let start = rand::thread_rng().gen_range(0..count);
    for offset in 0..count {
        let port = (first + (start + offset) % count) as u16;
        match bind(port) {
            Ok(socket) => return Ok(socket),
            Err(e) if matches!(e.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied) => {},
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AddrInUse,
        format!("streaming ports {first}-{last} are occupied or reserved; close unused streams or check port reservations")))
}
pub(crate) fn tcp(ip: IpAddr) -> io::Result<tokio::net::TcpListener> {
    allocate(UdpRange::default(), |port| crate::listen_socket::tcp(SocketAddr::new(ip, port)))
}
pub(crate) fn udp(ip: IpAddr, range: UdpRange) -> io::Result<tokio::net::UdpSocket> {
    allocate(range, |port| crate::listen_socket::udp(SocketAddr::new(ip, port)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_ports_and_explicit_disjoint_account_range_round_trip() {
        let old: crate::device_book::Sharing = serde_json::from_str("{}").unwrap();
        assert_eq!(old.stream_udp_ports.account_range(), UdpRange::default());
        assert!(!serde_json::to_value(old).unwrap().as_object().unwrap().contains_key("stream_udp_ports"));
        let mut ports = UdpPorts {
            account: Some(UdpRange::ACCOUNT_TRIAL),
            ..Default::default()
        };
        let restored: UdpPorts = serde_json::from_value(serde_json::to_value(ports).unwrap()).unwrap();
        assert_eq!(restored, ports);
        restored.validate().unwrap();
        ports.ip.last = UdpRange::ACCOUNT_TRIAL.first;
        assert!(ports.validate().is_err());
    }

    #[test]
    fn exhaustion_visits_every_port_without_falling_back() {
        let mut visited = std::collections::BTreeSet::new();
        let range = UdpRange { first: 65532, last: 65535 };
        let result = allocate(range, |port| {
            assert!(visited.insert(port));
            Err::<(), _>(io::Error::from(io::ErrorKind::AddrInUse))
        });
        assert_eq!(visited.len(), 4);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AddrInUse);
        let e = allocate(range, |_| Err::<(), _>(io::Error::from(io::ErrorKind::AddrNotAvailable)));
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::AddrNotAvailable);
        let port = allocate(UdpRange { first: 65535, last: 65535 }, Ok).unwrap();
        assert_eq!(port, 65535);
    }
    #[tokio::test]
    async fn ten_occupied_ports_fail_then_released_slot_is_reused() {
        let ip="127.0.0.41".parse().unwrap();
        let mut sockets=Vec::new();
        let ports = UdpRange::default();
        for _ in FIRST..=LAST {sockets.push(udp(ip, ports).unwrap());}
        assert_eq!(udp(ip, ports).unwrap_err().kind(),io::ErrorKind::AddrInUse);
        let released=sockets.pop().unwrap().local_addr().unwrap();
        let replacement=udp(ip, ports).unwrap();
        assert_eq!(replacement.local_addr().unwrap(),released);
        let mut tcp_sockets=Vec::new();
        for _ in FIRST..=LAST {tcp_sockets.push(tcp(ip).unwrap());}
        assert_eq!(tcp(ip).unwrap_err().kind(),io::ErrorKind::AddrInUse);
    }
    #[tokio::test]
    async fn concurrent_protocols_use_the_range_and_release_independently() {
        let ip = "127.0.0.1".parse().unwrap();
        let ports = UdpRange::default();
        let a = udp(ip, ports).unwrap(); let b = udp(ip, ports).unwrap();
        let tcp = tcp(ip).unwrap();
        for addr in [a.local_addr().unwrap(), b.local_addr().unwrap(), tcp.local_addr().unwrap()] {
            assert!((FIRST..=LAST).contains(&addr.port()));
        }
        assert_ne!(a.local_addr().unwrap(), b.local_addr().unwrap());
        let address = a.local_addr().unwrap(); drop(a);
        let _rebound = crate::listen_socket::udp(address).unwrap();
        b.send_to(b"live", address).await.unwrap();
        let mut data = [0; 8];
        assert_eq!(_rebound.recv_from(&mut data).await.unwrap().0, 4);
    }
}

//! Windows firewall changes have one owner and one structured execution path.
//! Existing rules retain their scope; inspection never claims remote reachability.
#[derive(Clone, Copy, Debug)]
pub struct Ports {
    pub service: u16,
    pub discovery: u16,
    pub ip_media: crate::stream_ports::UdpRange,
}

impl From<&crate::device_book::Sharing> for Ports {
    fn from(sharing: &crate::device_book::Sharing) -> Self {
        Self { service: sharing.service_port, discovery: sharing.discovery_port, ip_media: sharing.stream_udp_ports.ip }
    }
}

/// Bound the OS operation separately from the IPC transport. Both management
/// hops allow an additional margin for delivering the completed result.
pub const OPERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

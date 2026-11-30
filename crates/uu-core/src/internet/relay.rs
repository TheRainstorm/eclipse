//! A TURN/UDP listener whose credentials and relay sockets belong to live
//! signaling sessions. Only account-mode signaling creates these sessions.
mod sockets;
#[cfg(test)]
mod tests;

use anyhow::{ensure, Context, Result};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};
use tokio::{net::UdpSocket, runtime::Handle, sync::Semaphore};
use webrtc::{
    ice_transport::{ice_credential_type::RTCIceCredentialType, ice_server::RTCIceServer},
    turn::{
        self,
        auth::{generate_auth_key, AuthHandler},
        server::{
            config::{ConnConfig, ServerConfig},
            Server,
        },
    },
};
use zeroize::Zeroizing;

const REALM: &str = "eclipse-account-relay";
pub struct Config {
    pub bind: SocketAddr,
    pub public_ip: IpAddr,
    pub min_port: u16,
    pub max_port: u16,
}
struct Lease(AtomicBool);
impl Lease {
    fn active(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
struct Entry {
    username: String,
    password: Zeroizing<String>,
    key: Zeroizing<Vec<u8>>,
}
struct Session {
    lease: Arc<Lease>,
    roles: HashMap<String, Entry>,
}
#[derive(Default)]
struct Registry {
    closed: bool,
    sessions: HashMap<String, Session>,
}
#[derive(Default)]
struct Auth {
    registry: Mutex<Registry>,
    // turn 0.8 processes exactly one request at a time per UDP listener. Its
    // allocation callback has no username parameter. Record the lease selected
    // during auth of this request, and reset it at the next Allocate boundary.
    current: Mutex<Weak<Lease>>,
    even: AtomicBool,
}
impl AuthHandler for Auth {
    fn auth_handle(
        &self,
        username: &str,
        realm: &str,
        _src: SocketAddr,
    ) -> Result<Vec<u8>, turn::Error> {
        let (session, role) = username.split_once(':').ok_or(turn::Error::ErrNoSuchUser)?;
        let (role, _) = role.split_once(':').ok_or(turn::Error::ErrNoSuchUser)?;
        let r = self.registry.lock().unwrap();
        let (session, entry) = r
            .sessions
            .get(session)
            .and_then(|s| s.roles.get(role).map(|e| (s, e)))
            .filter(|(_, e)| realm == REALM && e.username == username)
            .ok_or(turn::Error::ErrNoSuchUser)?;
        *self.current.lock().unwrap() = Arc::downgrade(&session.lease);
        Ok(entry.key.to_vec())
    }
}
pub struct Relay {
    auth: Arc<Auth>,
    server: Arc<Server>,
    requests: Arc<Semaphore>,
    handle: Handle,
    url: String,
    listen: SocketAddr,
    released: tokio::sync::watch::Receiver<()>,
}
impl Relay {
    pub async fn start(config: Config) -> Result<Arc<Self>> {
        ensure!(
            config.bind.is_ipv4(),
            "account TURN requires an IPv4 listener"
        );
        let IpAddr::V4(public) = config.public_ip else {
            anyhow::bail!("account TURN requires an IPv4 relay address")
        };
        ensure!(
            crate::direct_ice::is_public_ipv4(public)
                || (config.bind.ip().is_loopback() && public.is_loopback()),
            "relay address must be public or on an isolated loopback listener"
        );
        ensure!(
            config.min_port > 0 && config.min_port <= config.max_port,
            "invalid TURN relay port range"
        );
        let socket = UdpSocket::bind(config.bind)
            .await
            .context("bind account TURN listener")?;
        let listen = socket.local_addr()?;
        ensure!(
            !(config.min_port..=config.max_port).contains(&listen.port()),
            "TURN listener overlaps relay port range"
        );
        let auth = Arc::new(Auth::default());
        let requests = Arc::new(Semaphore::new(1));
        let generator = sockets::Generator::new(&config, public, auth.clone())?;
        let (release, released) = tokio::sync::watch::channel(());
        let server = Server::new(ServerConfig {
            conn_configs: vec![ConnConfig {
                conn: Arc::new(sockets::Socket::listener(
                    socket,
                    requests.clone(),
                    auth.clone(),
                    release,
                )),
                relay_addr_generator: Box::new(generator),
            }],
            realm: REALM.into(),
            auth_handler: auth.clone(),
            channel_bind_timeout: Duration::ZERO,
            alloc_close_notify: None,
        })
        .await?;
        Ok(Arc::new(Self {
            auth,
            server: Arc::new(server),
            requests,
            handle: Handle::current(),
            listen,
            released,
            url: format!("turn:{public}:{}?transport=udp", listen.port()),
        }))
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.listen
    }
    pub fn issue(&self, session: &str, role: &str) -> Result<Vec<RTCIceServer>> {
        ensure!(
            !session.is_empty()
                && session.len() <= 96
                && session
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "invalid TURN session"
        );
        ensure!(
            matches!(role, "host" | "viewer"),
            "invalid TURN session role"
        );
        let mut registry = self.auth.registry.lock().unwrap();
        ensure!(!registry.closed, "TURN relay is closed");
        let s = registry
            .sessions
            .entry(session.into())
            .or_insert_with(|| Session {
                lease: Arc::new(Lease(AtomicBool::new(true))),
                roles: HashMap::new(),
            });
        let entry = s.roles.entry(role.into()).or_insert_with(|| {
            let username = format!("{session}:{role}:{}", uuid::Uuid::new_v4());
            let mut raw = Zeroizing::new([0u8; 32]);
            OsRng.fill_bytes(raw.as_mut());
            let password = Zeroizing::new(hex::encode(raw.as_slice()));
            let key = Zeroizing::new(generate_auth_key(&username, REALM, &password));
            Entry {
                username,
                password,
                key,
            }
        });
        Ok(vec![RTCIceServer {
            urls: vec![self.url.clone()],
            username: entry.username.clone(),
            credential: entry.password.to_string(),
            credential_type: RTCIceCredentialType::Password,
        }])
    }
    /// Callable during signaling cleanup. The authority and data sockets stop
    /// accepting the lease synchronously. Unbind allocations after completion
    /// of any Allocate request that had already passed authentication.
    pub fn revoke(&self, session: &str) {
        let mut registry = self.auth.registry.lock().unwrap();
        let Some(s) = registry.sessions.remove(session) else {
            return;
        };
        s.lease.0.store(false, Ordering::Release);
        drop(registry);
        let server = self.server.clone();
        let gate = self.requests.clone();
        self.handle.spawn(async move {
            if let Ok(_guard) = gate.acquire().await {
                for entry in s.roles.into_values() {
                    if let Err(error) = server.delete_allocations_by_username(entry.username).await
                    {
                        tracing::debug!(%error,"TURN allocation cleanup stopped");
                    }
                }
            }
        });
    }
    pub async fn close(&self) -> Result<()> {
        self.invalidate();
        Self::shutdown(&self.server, &self.requests, self.released.clone()).await
    }
    async fn shutdown(
        server: &Server,
        requests: &Semaphore,
        mut released: tokio::sync::watch::Receiver<()>,
    ) -> Result<()> {
        let _guard = requests.acquire().await?;
        if released.has_changed().is_err() {
            return Ok(());
        }
        // Remove the allocation records as well as stopping their tasks.
        // This also covers a pending revoke worker waiting behind shutdown.
        let users: std::collections::BTreeSet<_> = server
            .get_allocations_info(None)
            .await?
            .into_values()
            .map(|a| a.username)
            .collect();
        for name in users {
            server.delete_allocations_by_username(name).await?;
        }
        server.close().await?;
        // The server acknowledges its stop command before its UDP read loop
        // exits. Wait for the actual bound socket to be dropped before restart.
        tokio::time::timeout(Duration::from_secs(5), released.changed())
            .await
            .context("TURN listener did not release its UDP port")?
            .err()
            .context("unexpected TURN release notification")?;
        Ok(())
    }
    fn invalidate(&self) {
        let mut registry = self.auth.registry.lock().unwrap();
        registry.closed = true;
        for (_, s) in registry.sessions.drain() {
            s.lease.0.store(false, Ordering::Release);
        }
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.invalidate();
        let server = self.server.clone();
        let requests = self.requests.clone();
        let released = self.released.clone();
        self.handle.spawn(async move {
            let _ = Self::shutdown(&server, &requests, released).await;
        });
    }
}

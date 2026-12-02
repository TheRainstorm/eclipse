//! One deployment configuration, independent account/TURN and optional DHT
//! components. No account credentials or DHT identities are stored in YAML.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
    future::Future,
    io::Read,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::watch, task::JoinSet};
use uu_core::internet::{
    community::{bootstrap, mesh, server as community},
    relay, server, stun,
};

const DEFAULT_COMMUNITY_PORT: u16 = 3481;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    version: u32,
    turn: TurnConfig,
    #[serde(default)]
    community: CommunityConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnConfig {
    bind: SocketAddr,
    certificate: PathBuf,
    private_key: PathBuf,
    accounts_file: PathBuf,
    relay: Option<RelayConfig>,
    #[serde(default)]
    stun: Vec<String>,
    #[serde(default)]
    trusted_web_origins: Vec<String>,
    admin_web_bind: Option<SocketAddr>,
    stun_bind: Option<SocketAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelayConfig {
    public_ip: Ipv4Addr,
    #[serde(default = "relay_bind")]
    bind: SocketAddr,
    #[serde(default = "relay_min")]
    min_port: u16,
    #[serde(default = "relay_max")]
    max_port: u16,
}
fn relay_bind() -> SocketAddr {
    ([0, 0, 0, 0], 3478).into()
}
fn relay_min() -> u16 {
    49152
}
fn relay_max() -> u16 {
    49251
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CommunityConfig {
    enabled: bool,
    advertise: Option<SocketAddr>,
    bind: Option<SocketAddr>,
    state_dir: Option<PathBuf>,
    bootstrap: Option<PathBuf>,
}

#[derive(Clone)]
pub(super) struct CommunityNode {
    pub(super) advertise: SocketAddr,
    bind: Option<SocketAddr>,
    state_dir: PathBuf,
    seeds: Vec<mesh::Point>,
}
impl CommunityNode {
    pub(super) fn code(&self) -> Result<String> {
        mesh::code(&self.state_dir, self.advertise)
    }

    fn settings(&self) -> mesh::Config {
        mesh::Config {
            bind: self.bind,
            advertise: self.advertise,
            identity_dir: self.state_dir.clone(),
            seeds: self.seeds.clone(),
            max_online: community::DEFAULT_ONLINE_LIMIT,
            signal_kib_per_sec: community::DEFAULT_SIGNAL_KIB_PER_SEC,
        }
    }

    async fn serve(self, mut stop: watch::Receiver<bool>) -> Result<()> {
        while !*stop.borrow() {
            // DHT does not own account sessions. Its transient failures must
            // not tear down TURN; retry this component independently.
            let result = mesh::serve(self.settings(), stop.clone()).await;
            if *stop.borrow() {
                break;
            }
            match result {
                Ok(()) => tracing::warn!("community node stopped; retrying"),
                Err(error) => {
                    tracing::error!(%error, "community node unavailable; retrying independently of TURN")
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                changed = stop.wait_for(|value| *value) => { let _ = changed; break; }
            }
        }
        Ok(())
    }
}

pub(super) struct Deployment {
    pub(super) listener: server::ListenerConfig,
    pub(super) accounts_file: PathBuf,
    pub(super) relay: Option<relay::Config>,
    pub(super) stun_bind: Option<SocketAddr>,
    pub(super) community: Option<CommunityNode>,
}

fn resolve(base: &Path, value: PathBuf) -> PathBuf {
    if value.is_absolute() {
        value
    } else {
        base.join(value)
    }
}

fn read_config(path: &Path) -> Result<FileConfig> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("open deployment configuration {}", path.display()))?
        .take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_CONFIG_BYTES,
        "deployment YAML exceeds 64 KiB"
    );
    let config: FileConfig =
        uu_core::config_file::from_yaml(&bytes).context("invalid deployment YAML")?;
    ensure!(
        config.version == 1,
        "unsupported deployment configuration version"
    );
    Ok(config)
}

impl Deployment {
    pub(super) fn load(path: &Path) -> Result<Self> {
        let config = read_config(path)?;
        let base = path.parent().unwrap_or(Path::new("."));
        let turn = config.turn;
        ensure!(turn.admin_web_bind.is_none_or(|addr| addr.ip().is_loopback() && addr.port() != 0 && addr.port() != turn.bind.port()),
            "turn.admin_web_bind must use a loopback address and a separate, nonzero TCP port");
        let accounts_file = resolve(base, turn.accounts_file);
        let relay = turn.relay.map(|relay| relay::Config {
            public_ip: relay.public_ip.into(),
            bind: relay.bind,
            min_port: relay.min_port,
            max_port: relay.max_port,
        });
        let stun_bind = turn
            .stun_bind
            .filter(|bind| relay.as_ref().is_none_or(|r| r.bind != *bind));
        let node = config.community;
        let community = if node.enabled {
            let advertise = node
                .advertise
                .or_else(|| {
                    relay
                        .as_ref()
                        .map(|relay| SocketAddr::new(relay.public_ip, DEFAULT_COMMUNITY_PORT))
                })
                .context("community.advertise is required when no relay public IP is configured")?;
            ensure!(
                advertise.port() != 0
                    && !advertise.ip().is_unspecified()
                    && !advertise.ip().is_multicast(),
                "invalid community advertised address"
            );
            ensure!(
                node.bind
                    .is_none_or(|bind| bind.is_ipv4() == advertise.is_ipv4() && bind.port() != 0),
                "community bind and advertise must share an address family and a nonzero port"
            );
            let port = node.bind.unwrap_or(advertise).port();
            ensure!(
                relay.as_ref().is_none_or(|relay| relay.bind.port() != port
                    && !(relay.min_port..=relay.max_port).contains(&port)),
                "community UDP port overlaps the TURN listener or allocation range"
            );
            ensure!(
                stun_bind.is_none_or(|bind| bind.port() != port),
                "community UDP port overlaps the separate STUN listener"
            );
            let state_dir = node
                .state_dir
                .map(|path| resolve(base, path))
                .unwrap_or_else(|| {
                    accounts_file
                        .parent()
                        .unwrap_or(base)
                        .join("community-node")
                });
            let seeds = match node.bootstrap {
                Some(path) => bootstrap::load_file(&resolve(base, path))?,
                None => bootstrap::load_directory(&state_dir)?,
            };
            mesh::validate_points(&seeds)?;
            Some(CommunityNode {
                advertise,
                bind: node.bind,
                state_dir,
                seeds,
            })
        } else {
            None
        };
        Ok(Self {
            listener: server::ListenerConfig {
                bind: turn.bind,
                certificate: resolve(base, turn.certificate),
                private_key: resolve(base, turn.private_key),
                stun: turn.stun,
                trusted_web_origins: turn.trusted_web_origins,
                admin_web_bind: turn.admin_web_bind,
            },
            accounts_file,
            relay,
            stun_bind,
            community,
        })
    }

    pub(super) fn account_path(path: &Path) -> Result<PathBuf> {
        Ok(resolve(
            path.parent().unwrap_or(Path::new(".")),
            read_config(path)?.turn.accounts_file,
        ))
    }

    /// Each configured component owns its own sockets. Stop all on explicit
    /// shutdown or a fatal account/STUN failure and await their cleanup.
    pub(super) async fn serve(self, shutdown: impl Future<Output = Result<()>>) -> Result<()> {
        let (stop, receive) = watch::channel(false);
        let mut tasks = JoinSet::new();
        let Self {
            listener,
            accounts_file,
            relay,
            stun_bind,
            community,
        } = self;
        let rx = receive.clone();
        tasks.spawn(async move {
            server::serve_accounts(listener, accounts_file, relay, rx)
                .await
                .context("TURN account service")
        });
        if let Some(bind) = stun_bind {
            let rx = receive.clone();
            tasks.spawn(async move { stun::serve(bind, rx).await.context("STUN service") });
        }
        if let Some(node) = community {
            tasks.spawn(async move { node.serve(receive).await.context("community node") });
        }
        let mut result = tokio::select! {
            finished = tasks.join_next() => match finished {
                Some(Ok(Err(error))) => Err(error),
                Some(Err(error)) => Err(error.into()),
                _ => Err(anyhow::anyhow!("a service component stopped unexpectedly")),
            },
            shutdown = shutdown => shutdown,
        };
        stop.send_replace(true);
        while let Some(finished) = tasks.join_next().await {
            if let Err(error) = finished.map_err(anyhow::Error::from).and_then(|r| r) {
                if result.is_ok() {
                    result = Err(error);
                } else {
                    tracing::error!(%error, "component failed during shutdown");
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::internet::{account_client, accounts, nat};

    #[test]
    fn yaml_is_single_source_for_accounts_and_an_optional_node() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("server.yaml");
        let sample = include_str!("../../../tools/internet/server.example.yaml");
        let sample = sample
            .replace(
                "/var/lib/eclipse-signal/accounts.json",
                "state/accounts.json",
            )
            .replace("/etc/eclipse-signal/server.pem", "certificate.pem")
            .replace("/etc/eclipse-signal/server.key", "key.pem");
        std::fs::write(&path, sample.replace("enabled: true", "enabled: false")).unwrap();
        let only_turn = Deployment::load(&path).unwrap();
        assert!(only_turn.community.is_none());
        assert_eq!(
            only_turn.accounts_file,
            root.path().join("state/accounts.json")
        );
        assert_eq!(
            only_turn.listener.certificate,
            root.path().join("certificate.pem")
        );
        assert!(!root.path().join("state/community-node").exists());
        assert_eq!(
            Deployment::account_path(&path).unwrap(),
            only_turn.accounts_file
        );
        // An explicit, empty bootstrap config also guarantees this fixture
        // never contacts the project's public seed nodes.
        std::fs::write(root.path().join("bootstrap.yaml"), "bootstrap: []\n").unwrap();
        std::fs::write(&path, format!("{sample}\n  bootstrap: bootstrap.yaml\n")).unwrap();
        let both = Deployment::load(&path).unwrap();
        let node = both.community.unwrap();
        assert_eq!(node.advertise, "203.0.113.10:3481".parse().unwrap());
        assert_eq!(node.state_dir, root.path().join("state/community-node"));
        assert!(node.seeds.is_empty());
        let conflict = format!("{sample}\n  bind: \"0.0.0.0:3478\"\n");
        std::fs::write(&path, conflict).unwrap();
        assert!(Deployment::load(&path).is_err());
        std::fs::write(&path, sample.replace("version: 1", "version: 2")).unwrap();
        assert!(Deployment::load(&path).is_err());
    }

    #[tokio::test]
    async fn combined_service_keeps_turn_available_when_dht_retries_then_releases_both() {
        uu_core::install_crypto_provider();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("server.yaml");
        let cert_path = root.path().join("certificate.pem");
        let key_path = root.path().join("key.pem");
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        std::fs::write(&cert_path, cert.cert.pem()).unwrap();
        std::fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
        let accounts_path = root.path().join("accounts.json");
        let email = "owner@example.test";
        let password = "fixture-only-password";
        accounts::Store::new(accounts_path)
            .bootstrap(email, password)
            .unwrap();

        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let turn = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dht_blocker = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let allocation = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (tcp_addr, turn_addr, dht_addr, allocation_port) = (
            tcp.local_addr().unwrap(),
            turn.local_addr().unwrap(),
            dht_blocker.local_addr().unwrap(),
            allocation.local_addr().unwrap().port(),
        );
        drop((tcp, turn, allocation));
        std::fs::write(root.path().join("bootstrap.yaml"), "bootstrap: []\n").unwrap();
        std::fs::write(
            &path,
            format!(
                r#"
version: 1
turn:
  bind: "{tcp_addr}"
  certificate: certificate.pem
  private_key: key.pem
  accounts_file: accounts.json
  relay:
    public_ip: 127.0.0.1
    bind: "{turn_addr}"
    min_port: {allocation_port}
    max_port: {allocation_port}
community:
  enabled: true
  advertise: "{dht_addr}"
  bind: "{dht_addr}"
  state_dir: community
  bootstrap: bootstrap.yaml
"#
            ),
        )
        .unwrap();
        let service = Deployment::load(&path).unwrap();
        let code = service.community.as_ref().unwrap().code().unwrap();
        let point = mesh::Point::parse(&code).unwrap();
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(service.serve(async {
            shutdown.await?;
            Ok(())
        }));
        let origin = format!("wss://{tcp_addr}");
        let login = || {
            account_client::manage_with_verification(
                &origin,
                Some(&cert_path),
                email,
                password,
                accounts::Action::List,
                true,
            )
        };
        // Real WSS authentication and STUN keep working although the DHT
        // socket is intentionally occupied in this isolated test.
        let view = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Ok(view) = login().await {
                    break view;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(view.email, email);
        let report = nat::probe(
            vec![format!("stun:{turn_addr}")],
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
        assert!(report.observations.iter().any(|item| item.mapped.is_some()));
        drop(dht_blocker);
        let mapped = tokio::time::timeout(Duration::from_secs(18), async {
            loop {
                if let Ok(mapped) = mesh::probe(&point).await {
                    break mapped;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .unwrap();
        assert!(mapped.ip().is_loopback());
        assert_eq!(login().await.unwrap().email, email);
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(std::net::UdpSocket::bind(dht_addr).is_ok());
        assert!(std::net::UdpSocket::bind(turn_addr).is_ok());
    }
}

//! Standalone self-hosted rendezvous process, without desktop access.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};
use tokio::sync::watch;

#[path = "uu-signal/groups.rs"]
mod groups;
#[path = "../community_mesh_cli.rs"]
mod community_mesh_cli;

#[derive(Parser)]
#[command(subcommand_negates_reqs = true)]
struct Args {
    #[command(subcommand)]
    command: Option<Action>,
    #[arg(long, default_value = "127.0.0.1:8443")]
    bind: SocketAddr,
    #[arg(long, required = true)]
    certificate: Option<PathBuf>,
    #[arg(long, required = true)]
    private_key: Option<PathBuf>,
    #[arg(long, required_unless_present = "accounts_file", conflicts_with = "accounts_file")]
    groups_file: Option<PathBuf>,
    /// Use account/device authentication and serve the account control endpoint.
    #[arg(long, conflicts_with_all = ["turn_url", "turn_secret_file"])]
    accounts_file: Option<PathBuf>,
    /// Public address of the account service's revocable UDP relay.
    #[arg(long, requires = "accounts_file")]
    relay_public_ip: Option<std::net::Ipv4Addr>,
    /// Local UDP listener for the account relay (default 0.0.0.0:3478).
    #[arg(long, requires = "relay_public_ip")]
    relay_bind: Option<SocketAddr>,
    #[arg(long, requires = "relay_public_ip", default_value_t = 49152)]
    relay_min_port: u16,
    #[arg(long, requires = "relay_public_ip", default_value_t = 49251)]
    relay_max_port: u16,
    #[arg(long)]
    stun: Vec<String>,
    #[arg(long)]
    stun_bind: Option<SocketAddr>,
    #[arg(long, requires = "turn_secret_file")]
    turn_url: Vec<String>,
    #[arg(long, requires = "turn_url")]
    turn_secret_file: Option<PathBuf>,
    #[arg(long, default_value_t = 86400)]
    turn_ttl_seconds: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn group_invitation_does_not_require_the_server_private_key_or_listener() {
        let args = Args::try_parse_from([
            "eclipse-signal",
            "group",
            "create",
            "--file",
            "groups.json",
            "--name",
            "Generated service",
            "--url",
            "wss://service.example:9443/v1/signal",
        ])
        .unwrap();
        assert!(matches!(args.command, Some(Action::Group { .. })));
        assert!(args.private_key.is_none() && args.certificate.is_none());
    }
    #[test]
    fn turn_requires_matching_secret_and_urls() {
        let base = [
            "eclipse-signal",
            "--certificate",
            "cert",
            "--private-key",
            "key",
            "--groups-file",
            "groups.json",
        ];
        assert!(Args::try_parse_from(base).is_ok());
        assert!(Args::try_parse_from(
            base.into_iter()
                .chain(["--turn-url", "turn:service.example:3478"])
        )
        .is_err());
        assert!(Args::try_parse_from(base.into_iter().chain([
            "--turn-url",
            "turn:service.example:3478",
            "--turn-secret-file",
            "secret"
        ]))
        .is_ok());
    }

    #[test]
    fn account_mode_uses_a_device_registry_and_revocable_relay_only() {
        let base = ["eclipse-signal", "--certificate", "cert", "--private-key", "key", "--accounts-file", "accounts.json"];
        assert!(Args::try_parse_from(base).is_ok());
        assert!(Args::try_parse_from(base.into_iter().chain(["--relay-public-ip", "192.0.2.8"])).is_ok());
        assert!(Args::try_parse_from(base.into_iter().chain(["--groups-file", "groups.json"])).is_err());
        assert!(Args::try_parse_from(base.into_iter().chain(["--turn-url", "turn:example.test:3478", "--turn-secret-file", "secret"])).is_err());
        assert!(Args::try_parse_from(["eclipse-signal", "bootstrap-admin", "--email", "operator@example.test", "--accounts-file", "accounts.json"]).is_ok());
    }
    #[test]
    fn community_has_no_group_or_turn_requirements() {
        let serve = [
            "eclipse-signal", "community", "serve", "--certificate", "cert", "--private-key", "key",
        ];
        let args = Args::try_parse_from(serve).unwrap();
        assert!(matches!(args.command, Some(Action::Community { command: Community::Serve { .. } })));
        assert!(args.groups_file.is_none() && args.turn_url.is_empty());
        assert!(Args::try_parse_from(serve.into_iter().chain(["--turn-url", "turn:service.example:3478"])).is_err());
    }
}
#[derive(Subcommand)]
enum Action {
    /// Create the first administrator. Read the password from redirected stdin.
    BootstrapAdmin {
        #[arg(long)]
        accounts_file: PathBuf,
        #[arg(long)]
        email: String,
    },
    /// Manage isolated private device groups on this server.
    Group {
        #[command(subcommand)]
        command: groups::Command,
    },
    /// Run or advertise a direct-only volunteer node without an account database.
    Community {
        #[command(subcommand)]
        command: Community,
    },
}
#[derive(Subcommand)]
enum Community {
    /// Serve the peer-discovered community network on one UDP port.
    MeshServe(community_mesh_cli::Serve),
    /// Print a peer-discovered node code.
    MeshCode(community_mesh_cli::Code),
    /// Check QUIC identity and STUN reachability over the same UDP port.
    MeshProbe(community_mesh_cli::Probe),
    /// Serve UDP presence and STUN, plus on-demand TLS signaling.
    Serve {
        #[arg(long, default_value = "127.0.0.1:9443")]
        signal_bind: SocketAddr,
        #[arg(long, default_value = "127.0.0.1:3478")]
        udp_bind: SocketAddr,
        #[arg(long)]
        certificate: PathBuf,
        #[arg(long)]
        private_key: PathBuf,
        #[arg(long, default_value_t = uu_core::internet::community::server::DEFAULT_ONLINE_LIMIT)]
        max_online: usize,
        #[arg(long, default_value_t = uu_core::internet::community::server::DEFAULT_SIGNAL_KIB_PER_SEC)]
        signal_kib_per_sec: usize,
    },
    /// Print a node code for the receiver's community connection settings.
    Code {
        #[arg(long)]
        url: String,
        #[arg(long, default_value_t = uu_core::internet::community::DEFAULT_UDP_PORT)]
        udp_port: u16,
        #[arg(long)]
        ca: Option<PathBuf>,
    },
}

async fn community(command: Community) -> Result<()> {
    use uu_core::internet::community::{Node, server};
    use community_mesh_cli::Command;
    match command {
        Community::MeshServe(args) => community_mesh_cli::run(Command::Serve(args)).await,
        Community::MeshCode(args) => community_mesh_cli::run(Command::Code(args)).await,
        Community::MeshProbe(args) => community_mesh_cli::run(Command::Probe(args)).await,
        Community::Serve { signal_bind, udp_bind, certificate, private_key, max_online, signal_kib_per_sec } => {
            let (stop, receive) = watch::channel(false);
            let serving = server::serve(server::Config {
                udp_bind, signal_bind, certificate, private_key, max_online, signal_kib_per_sec,
            }, receive);
            tokio::pin!(serving);
            tokio::select! {
                result = &mut serving => result,
                result = tokio::signal::ctrl_c() => {
                    result?;
                    stop.send_replace(true);
                    serving.await
                },
            }
        }
        Community::Code { url, udp_port, ca } => {
            let ca = ca.map(|path| {
                anyhow::ensure!(path.metadata()?.len() <= 2048, "community CA file is too large");
                Ok::<_, anyhow::Error>(std::fs::read_to_string(path)?)
            }).transpose()?;
            println!("{}", Node::new(&url, udp_port, ca)?.encode()?);
            Ok(())
        }
    }
}
fn bootstrap_admin(path: PathBuf, email: &str) -> Result<()> {
    use std::io::{IsTerminal, Read};
    let input = std::io::stdin();
    anyhow::ensure!(!input.is_terminal(), "provide the password through redirected stdin");
    let mut password = String::new();
    input.lock().take(1027).read_to_string(&mut password)?;
    anyhow::ensure!(password.len() <= 1026, "password input too long");
    let password = password.strip_suffix("\r\n").or_else(|| password.strip_suffix('\n')).unwrap_or(&password);
    uu_core::internet::accounts::Store::new(path).bootstrap(email, password)?;
    println!("Administrator created.");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(false)
        .init();
    let args = Args::parse();
    match args.command {
        Some(Action::BootstrapAdmin {accounts_file,email}) => return bootstrap_admin(accounts_file, &email),
        Some(Action::Group { command }) => return groups::run(command),
        Some(Action::Community { command }) => return community(command).await,
        None => {}
    }
    let turn = if args.turn_url.is_empty() {
        None
    } else {
        Some(uu_core::internet::server::TurnConfig {
            urls: args.turn_url,
            secret_file: args
                .turn_secret_file
                .context("--turn-url requires --turn-secret-file")?,
            credential_lifetime: std::time::Duration::from_secs(args.turn_ttl_seconds),
        })
    };
    let (stop, rx) = watch::channel(false);
    use uu_core::internet::server;
    let certificate = args.certificate.context("--certificate is required")?;
    let private_key = args.private_key.context("--private-key is required")?;
    let service_stop = rx.clone();
    let relay = args.relay_public_ip.map(|ip| uu_core::internet::relay::Config {
        public_ip: ip.into(),
        bind: args.relay_bind.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 3478))),
        min_port: args.relay_min_port,
        max_port: args.relay_max_port,
    });
    let stun_bind = args.stun_bind.filter(|bind| relay.as_ref().is_none_or(|r| r.bind != *bind));
    let service = async move {
        if let Some(path) = args.accounts_file {
            let listener = server::ListenerConfig {bind: args.bind, certificate, private_key, stun: args.stun};
            server::serve_accounts(listener, path, relay, service_stop).await
        } else {
            let config = server::Config {bind: args.bind, certificate, private_key, stun: args.stun, turn,
                groups_file: args.groups_file.context("--groups-file or --accounts-file is required")?};
            server::serve(config, service_stop).await
        }
    };
    let stun = async {
        if let Some(bind) = stun_bind {
            uu_core::internet::stun::serve(bind, rx).await
        } else {
            std::future::pending::<Result<()>>().await
        }
    };
    tokio::pin!(service);
    tokio::pin!(stun);
    tokio::select! {
        result=&mut service=>{stop.send_replace(true);if stun_bind.is_some(){stun.await?;}result},
        result=&mut stun=>{stop.send_replace(true);service.await?;result},
        _=tokio::signal::ctrl_c()=>{stop.send_replace(true);service.await?;if stun_bind.is_some(){stun.await?;}Ok(())}
    }
}

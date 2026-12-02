//! Standalone self-hosted rendezvous process, without desktop access.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};

#[path = "../community_mesh_cli.rs"]
mod community_mesh_cli;
#[path = "../server_deployment.rs"]
mod deployment;

#[derive(Parser)]
#[command(version, subcommand_negates_reqs = true)]
struct Args {
    #[command(subcommand)]
    command: Option<Action>,
    /// YAML deployment: account TURN plus an optional community DHT node.
    #[arg(long, conflicts_with_all = ["bind", "certificate", "private_key", "accounts_file", "relay_public_ip", "relay_bind", "relay_min_port", "relay_max_port", "stun", "stun_bind", "admin_web_bind"])]
    config: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1:8443")]
    bind: SocketAddr,
    #[arg(long, required_unless_present = "config")]
    certificate: Option<PathBuf>,
    #[arg(long, required_unless_present = "config")]
    private_key: Option<PathBuf>,
    /// Use account/device authentication and serve the account control endpoint.
    #[arg(long, required_unless_present = "config")]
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
    /// Optional local web administration address, e.g. 127.0.0.1:9460.
    #[arg(long)]
    admin_web_bind: Option<SocketAddr>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deployment_yaml_and_subcommands_have_unambiguous_configuration_ownership() {
        assert!(Args::try_parse_from(["eclipse-signal", "--config", "server.yaml"]).is_ok());
        assert!(Args::try_parse_from([
            "eclipse-signal",
            "--config",
            "server.yaml",
            "--bind",
            "127.0.0.1:8443"
        ])
        .is_err());
        assert!(Args::try_parse_from([
            "eclipse-signal",
            "bootstrap-admin",
            "--config",
            "server.yaml",
            "--email",
            "owner@example.test"
        ])
        .is_ok());
        assert!(Args::try_parse_from([
            "eclipse-signal",
            "community-code",
            "--config",
            "server.yaml"
        ])
        .is_ok());
    }
    #[test]
    fn account_mode_uses_a_device_registry_and_revocable_relay_only() {
        let base = [
            "eclipse-signal",
            "--certificate",
            "cert",
            "--private-key",
            "key",
            "--accounts-file",
            "accounts.json",
        ];
        assert!(Args::try_parse_from(base).is_ok());
        assert!(Args::try_parse_from([
            "eclipse-signal",
            "--certificate",
            "cert",
            "--private-key",
            "key"
        ])
        .is_err());
        assert!(Args::try_parse_from(["eclipse-signal", "group", "list"]).is_err());
        assert!(Args::try_parse_from(["eclipse-signal", "community", "serve"]).is_err());
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--relay-public-ip", "192.0.2.8"]))
                .is_ok()
        );
        assert!(
            Args::try_parse_from(base.into_iter().chain(["--groups-file", "groups.json"])).is_err()
        );
        assert!(Args::try_parse_from(base.into_iter().chain([
            "--turn-url",
            "turn:example.test:3478",
            "--turn-secret-file",
            "secret"
        ]))
        .is_err());
        assert!(Args::try_parse_from([
            "eclipse-signal",
            "bootstrap-admin",
            "--email",
            "operator@example.test",
            "--accounts-file",
            "accounts.json"
        ])
        .is_ok());
    }
}
#[derive(Subcommand)]
enum Action {
    /// Create the first administrator. Read the password from redirected stdin.
    BootstrapAdmin {
        #[arg(long, required_unless_present = "config", conflicts_with = "config")]
        accounts_file: Option<PathBuf>,
        #[arg(long, required_unless_present = "accounts_file")]
        config: Option<PathBuf>,
        #[arg(long)]
        email: String,
    },
    /// Print the node code of the optional community component in a deployment.
    CommunityCode {
        #[arg(long)]
        config: PathBuf,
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
}

async fn community(command: Community) -> Result<()> {
    use community_mesh_cli::Command;
    match command {
        Community::MeshServe(args) => community_mesh_cli::run(Command::Serve(args)).await,
        Community::MeshCode(args) => community_mesh_cli::run(Command::Code(args)).await,
        Community::MeshProbe(args) => community_mesh_cli::run(Command::Probe(args)).await,
    }
}
fn bootstrap_admin(path: PathBuf, email: &str) -> Result<()> {
    use std::io::{IsTerminal, Read};
    let input = std::io::stdin();
    anyhow::ensure!(
        !input.is_terminal(),
        "provide the password through redirected stdin"
    );
    let mut password = String::new();
    input.lock().take(1027).read_to_string(&mut password)?;
    anyhow::ensure!(password.len() <= 1026, "password input too long");
    let password = password
        .strip_suffix("\r\n")
        .or_else(|| password.strip_suffix('\n'))
        .unwrap_or(&password);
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
        Some(Action::BootstrapAdmin {
            accounts_file,
            config,
            email,
        }) => {
            let path = match config {
                Some(config) => deployment::Deployment::account_path(&config)?,
                None => accounts_file.context("--accounts-file is required")?,
            };
            return bootstrap_admin(path, &email);
        }
        Some(Action::CommunityCode { config }) => {
            let node = deployment::Deployment::load(&config)?
                .community
                .context("community is disabled")?;
            println!("{}", node.code()?);
            return Ok(());
        }
        Some(Action::Community { command }) => return community(command).await,
        None => {}
    }
    let deployment = if let Some(config) = args.config {
        deployment::Deployment::load(&config)?
    } else {
        let relay = args
            .relay_public_ip
            .map(|ip| uu_core::internet::relay::Config {
                public_ip: ip.into(),
                bind: args
                    .relay_bind
                    .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 3478))),
                min_port: args.relay_min_port,
                max_port: args.relay_max_port,
            });
        let stun_bind = args
            .stun_bind
            .filter(|bind| relay.as_ref().is_none_or(|r| r.bind != *bind));
        deployment::Deployment {
            listener: uu_core::internet::server::ListenerConfig {
                bind: args.bind,
                certificate: args.certificate.context("--certificate is required")?,
                private_key: args.private_key.context("--private-key is required")?,
                stun: args.stun,
                trusted_web_origins: vec![],
                admin_web_bind: args.admin_web_bind,
            },
            accounts_file: args.accounts_file.context("--accounts-file is required")?,
            relay,
            stun_bind,
            community: None,
        }
    };
    deployment
        .serve(community_mesh_cli::shutdown_signal())
        .await
}

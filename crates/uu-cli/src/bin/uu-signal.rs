//! Standalone self-hosted rendezvous process, without desktop access.
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};
use tokio::sync::watch;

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
    /// Use account/device authentication and serve the account control endpoint.
    #[arg(long, required = true)]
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

}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn account_mode_uses_a_device_registry_and_revocable_relay_only() {
        let base = ["eclipse-signal", "--certificate", "cert", "--private-key", "key", "--accounts-file", "accounts.json"];
        assert!(Args::try_parse_from(base).is_ok());
        assert!(Args::try_parse_from(["eclipse-signal", "--certificate", "cert", "--private-key", "key"]).is_err());
        assert!(Args::try_parse_from(["eclipse-signal", "group", "list"]).is_err());
        assert!(Args::try_parse_from(["eclipse-signal", "community", "serve"]).is_err());
        assert!(Args::try_parse_from(base.into_iter().chain(["--relay-public-ip", "192.0.2.8"])).is_ok());
        assert!(Args::try_parse_from(base.into_iter().chain(["--groups-file", "groups.json"])).is_err());
        assert!(Args::try_parse_from(base.into_iter().chain(["--turn-url", "turn:example.test:3478", "--turn-secret-file", "secret"])).is_err());
        assert!(Args::try_parse_from(["eclipse-signal", "bootstrap-admin", "--email", "operator@example.test", "--accounts-file", "accounts.json"]).is_ok());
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
        Some(Action::Community { command }) => return community(command).await,
        None => {}
    }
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
    let path = args.accounts_file.context("--accounts-file is required")?;
    let listener = server::ListenerConfig {bind: args.bind, certificate, private_key, stun: args.stun};
    let service = server::serve_accounts(listener, path, relay, service_stop);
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

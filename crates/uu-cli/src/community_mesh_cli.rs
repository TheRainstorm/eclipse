use anyhow::{ensure, Result};
use clap::{Args, Subcommand};
use std::{net::SocketAddr, path::PathBuf};
use tokio::sync::watch;
use uu_core::internet::community::{bootstrap, mesh, server};

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run a community node on one UDP port. No media is relayed.
    Serve(Serve),
    /// Print a code containing this node's public address and identity.
    Code(Code),
    /// Check the node's UDP reachability and identity from another network.
    Probe(Probe),
}

#[derive(Args, Debug)]
pub struct Code {
    /// Externally reachable IP:port, or [IPv6]:port.
    #[arg(long)]
    advertise: SocketAddr,
    /// Retain this directory across restarts to keep the node identity.
    #[arg(long, default_value = "community-node")]
    state_dir: PathBuf,
}

#[derive(Args, Debug)]
pub struct Serve {
    #[command(flatten)]
    node: Code,
    /// Local UDP bind. By default use the advertised address if local, otherwise the family wildcard.
    #[arg(long)]
    bind: Option<SocketAddr>,
    /// File with a v2 node code. Repeat to join more than one known node.
    #[arg(long)]
    seed: Vec<PathBuf>,
    /// YAML bootstrap list. Defaults to community.yaml in the state directory when no --seed is supplied.
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long, default_value_t = server::DEFAULT_ONLINE_LIMIT)]
    max_online: usize,
    #[arg(long, default_value_t = server::DEFAULT_SIGNAL_KIB_PER_SEC)]
    signal_kib_per_sec: usize,
}

#[derive(Args, Debug)]
pub struct Probe {
    /// File containing the node code printed by `code`.
    #[arg(long)]
    node: PathBuf,
}

fn load(path: PathBuf) -> Result<mesh::Point> {
    ensure!(
        path.metadata()?.len() <= 16 * 1024,
        "community node code file is too large"
    );
    mesh::Point::parse(&std::fs::read_to_string(path)?)
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { _ = term.recv() => Ok(()), result = tokio::signal::ctrl_c() => Ok(result?) }
    }
    #[cfg(not(unix))]
    {
        Ok(tokio::signal::ctrl_c().await?)
    }
}

pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Serve(Serve {
            node,
            bind,
            seed,
            config,
            max_online,
            signal_kib_per_sec,
        }) => {
            ensure!(
                seed.len() <= uu_core::internet::community::MAX_NODES,
                "too many community seed files"
            );
            let mut seeds = match config {
                Some(path) => bootstrap::load_file(&path)?,
                None if seed.is_empty() => bootstrap::load_directory(&node.state_dir)?,
                None => Vec::new(),
            };
            for path in seed { let point=load(path)?; if !seeds.contains(&point) {seeds.push(point);} }
            mesh::validate_points(&seeds)?;
            let (stop, receive) = watch::channel(false);
            let serving = mesh::serve(
                mesh::Config {
                    bind,
                    advertise: node.advertise,
                    identity_dir: node.state_dir,
                    seeds,
                    max_online,
                    signal_kib_per_sec,
                },
                receive,
            );
            tokio::pin!(serving);
            tokio::select! {
                result = &mut serving => result,
                result = shutdown_signal() => { result?; stop.send_replace(true); serving.await }
            }
        }
        Command::Code(Code {
            advertise,
            state_dir,
        }) => {
            println!("{}", mesh::code(&state_dir, advertise)?);
            Ok(())
        }
        Command::Probe(Probe { node }) => {
            let point = load(node)?;
            let mapped = mesh::probe(&point).await?;
            println!(
                "Community node {} verified over UDP; STUN mapped address: {mapped}",
                point.address
            );
            match mesh::probe_routing(&point).await? {
                Some(neighbors) => println!("DHT FIND_NODE verified; {} returned neighbors independently verified",neighbors.len()),
                None => println!("Peer supports legacy v2 discovery only"),
            }
            Ok(())
        }
    }
}

//! Generated media only. The fixture requires an explicit, private temporary directory.
use anyhow::{ensure, Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use uu_core as corelib;
use uu_core::{
    device_auth::{PairApproval, PairingControl},
    device_internet::EndpointStatus,
    device_trust::{Permissions, TrustStore},
    internet::{
        self, account_client, accounts, enrollment, relay,
        server::{serve_accounts, ListenerConfig},
    },
    native,
    shared_host::{Access, SessionGate},
    Config as AppConfig,
};
#[path = "../src/internet/server/web_fixture.rs"]
mod fixture;
#[tokio::main]
async fn main() -> Result<()> {
    fixture::run().await
}

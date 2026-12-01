//! Explicit, one-use HTTPS viewer for a host-selected read-only source.
mod http;
mod offer;
mod session;

use anyhow::{ensure, Context, Result};
use rand::{rngs::OsRng, RngCore};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::watch,
    task::JoinSet,
    time::{timeout, Instant},
};
use tokio_rustls::TlsAcceptor;
use url::Url;
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Synthetic,
    Desktop,
}
impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Synthetic => "synthetic",
            Self::Desktop => "desktop",
        }
    }
    fn validate(self) -> Result<()> {
        if self == Self::Desktop {
            ensure!(
                cfg!(any(windows, target_os = "linux")),
                "desktop preview requires Windows or a Linux X11 session"
            );
            #[cfg(windows)]
            ensure!(
                !crate::host_lock::console_desktop()?.locked,
                "unlock the host's physical console before sharing the primary display"
            );
            #[cfg(target_os = "linux")]
            ensure!(
                !uu_capture::uses_wayland()
                    && std::env::var_os("XDG_SESSION_TYPE").as_deref()
                        != Some(std::ffi::OsStr::new("wayland"))
                    && std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
                "desktop preview requires a local X11 display on Linux"
            );
        }
        Ok(())
    }
}

pub struct Config {
    pub source: Source,
    pub bind: SocketAddr,
    pub origin: Option<String>,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub code_lifetime: Duration,
    pub session_limit: Duration,
}

struct Grant {
    digest: Mutex<Option<[u8; 32]>>,
    until: Instant,
}
impl Grant {
    fn consume(&self, code: &str) -> bool {
        let mut expected = self.digest.lock().unwrap();
        if Instant::now() >= self.until || code.len() != 64 {
            return false;
        }
        let actual: [u8; 32] = Sha256::digest(code.as_bytes()).into();
        if expected
            .as_ref()
            .is_some_and(|value| bool::from(value.ct_eq(&actual)))
        {
            expected.take();
            true
        } else {
            false
        }
    }
    fn spent(&self) -> bool {
        self.digest.lock().unwrap().is_none()
    }
}
struct State {
    source: Source,
    origin: String,
    authority: String,
    grant: Grant,
    session_limit: Duration,
}
pub struct Preview {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    state: Arc<State>,
}
impl Preview {
    /// Return the clear code to the invoking console exactly once; only its
    /// digest is kept by the service.
    pub async fn bind(config: Config) -> Result<(Self, Zeroizing<String>)> {
        ensure!(
            !config.bind.ip().is_unspecified() && !config.bind.ip().is_multicast(),
            "select a concrete interface for the preview"
        );
        for limit in [config.code_lifetime, config.session_limit] {
            ensure!(
                (1..=600).contains(&limit.as_secs()),
                "preview limits must be 1..600 seconds"
            );
        }
        config.source.validate()?;
        crate::install_crypto_provider();
        let certs =
            CertificateDer::pem_file_iter(&config.certificate)?.collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_file(&config.private_key)?;
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        let listener = TcpListener::bind(config.bind)
            .await
            .context("bind HTTPS preview listener")?;
        let addr = listener.local_addr()?;
        let origin = config.origin.unwrap_or_else(|| format!("https://{addr}"));
        let url = Url::parse(&origin)?;
        ensure!(
            url.scheme() == "https"
                && url.host().is_some()
                && url.port_or_known_default() == Some(addr.port())
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "origin must be a bare HTTPS origin on the preview listener port"
        );
        let origin = url.origin().ascii_serialization();
        let authority = origin
            .strip_prefix("https://")
            .context("invalid HTTPS origin")?
            .to_owned();
        let mut bytes = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(bytes.as_mut());
        let code = Zeroizing::new(hex::encode(bytes.as_slice()));
        let state = State {
            source: config.source,
            origin,
            authority,
            grant: Grant {
                digest: Mutex::new(Some(Sha256::digest(code.as_bytes()).into())),
                until: Instant::now() + config.code_lifetime,
            },
            session_limit: config.session_limit,
        };
        Ok((
            Self {
                listener,
                acceptor: TlsAcceptor::from(Arc::new(tls)),
                state: Arc::new(state),
            },
            code,
        ))
    }
    pub fn origin(&self) -> &str {
        &self.state.origin
    }
    pub async fn serve(self, mut stop: watch::Receiver<bool>) -> Result<()> {
        let mut workers = JoinSet::new();
        let (cancel, closing) = watch::channel(false);
        let result = loop {
            if *stop.borrow() {
                break Ok(());
            }
            tokio::select! {
                _=stop.changed()=>break Ok(()),
                _=tokio::time::sleep_until(self.state.grant.until), if !self.state.grant.spent()=> {
                    if !self.state.grant.spent(){break Ok(());}
                }
                connection=self.listener.accept(),if workers.len()<8=>{
                    let (socket, peer)=match connection {Ok(pair)=>pair,Err(error)=>break Err(error.into())};
                    let local=match socket.local_addr(){Ok(addr)=>addr,Err(error)=>break Err(error.into())};
                    let acceptor=self.acceptor.clone();let state=self.state.clone();let stop=closing.clone();
                    workers.spawn(async move{
                        let Ok(Ok(tls))=timeout(Duration::from_secs(5),acceptor.accept(socket)).await else{return Ok(false)};
                        http::handle(tls,local,peer,state,stop).await
                    });
                }
                done=workers.join_next(), if !workers.is_empty()=>match done {
                    Some(Ok(Ok(true)))=>break Ok(()),
                    Some(Ok(Err(error)))=>tracing::debug!(%error,"preview connection closed"),
                    Some(Err(error))=>break Err(error.into()),
                    _=>{}
                }
            }
        };
        cancel.send_replace(true);
        if self.state.grant.spent() {
            // Let the authorized peer close its encoder, UDP mux and RTP
            // tasks even if the CLI cancellation sender was dropped.
            let _ = timeout(Duration::from_secs(18), async {
                while workers.join_next().await.is_some() {}
            })
            .await;
        }
        workers.shutdown().await;
        result
    }
}

#[cfg(test)]
mod tests;

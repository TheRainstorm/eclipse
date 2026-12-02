//! Isolated browser account fixture, shared by the WSS regression and the CLI example.
use super::*;
#[cfg(target_os = "linux")]
#[path = "../../../../../tools/native/owned_display.rs"]
mod owned_display;
fn private_write(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing fixture directory")?)?;
    temp.write_all(data)?;
    temp.persist(path)?;
    Ok(())
}
pub(super) fn profile(root: &Path, name: &str) -> AppConfig {
    AppConfig {
        data_dir: root.join(name),
        state_dir: root.join(format!("{name}-state")),
        signaling_host: "unused.invalid".into(),
    }
}
pub(super) struct Lab {
    pub(super) server: String,
    pub(super) ca: PathBuf,
    pub(super) email: String,
    pub(super) password: zeroize::Zeroizing<String>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<()>>,
}
impl Lab {
    pub(super) async fn new(root: &Path, app: &str) -> Result<Self> {
        corelib::install_crypto_provider();
        let ca = root.join("ca.pem");
        let key = root.join("tls.key");
        let tls = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        private_write(&ca, tls.cert.pem().as_bytes())?;
        private_write(&key, tls.key_pair.serialize_pem().as_bytes())?;
        let ip = std::net::Ipv4Addr::LOCALHOST;
        let bind = std::net::TcpListener::bind((ip, 0))?.local_addr()?;
        let dbfile = root.join("accounts.json");
        let db = accounts::Store::new(dbfile.clone());
        let email = "browser-owner@example.test".to_owned();
        let password = zeroize::Zeroizing::new(hex::encode(rand::random::<[u8; 24]>()));
        db.bootstrap(&email, &password)?;
        let (stop, rx) = watch::channel(false);
        let cfg = ListenerConfig {
            bind,
            private_key: key,
            certificate: ca.clone(),
            stun: vec![],
            trusted_web_origins: vec![app.into()],
            admin_web_bind: None,
        };
        let relay = relay::Config {
            bind: (ip, 0).into(),
            public_ip: ip.into(),
            min_port: 39000,
            max_port: 39150,
        };
        let runner = std::env::var_os("ECLIPSE_BROWSER_SIGNAL_BINARY");
        let task = if let Some(binary) = runner {
            let yaml = root.join("server.yaml");
            let doc=format!("version: 1\nturn:\n  bind: \"{bind}\"\n  accounts_file: accounts.json\n  certificate: ca.pem\n  private_key: tls.key\n  trusted_web_origins: [{}]\n  relay:\n    public_ip: 127.0.0.1\n    bind: \"127.0.0.1:0\"\n    min_port: 39000\n    max_port: 39150\n",serde_json::to_string(app)?);
            private_write(&yaml, doc.as_bytes())?;
            struct Child(std::process::Child);
            impl Drop for Child {
                fn drop(&mut self) {
                    if self.0.try_wait().ok().flatten().is_none() {
                        let _ = self.0.kill();
                        let _ = self.0.wait();
                    }
                }
            }
            let mut child = Child(
                std::process::Command::new(binary)
                    .args(["--config", yaml.to_str().context("invalid fixture path")?])
                    .spawn()?,
            );
            let mut stop = rx;
            tokio::spawn(async move {
                loop {
                    if let Some(status) = child.0.try_wait()? {
                        anyhow::bail!("fixture server exited: {:?}", status.code());
                    }
                    tokio::select! { _=stop.changed()=>return Ok(()), _=tokio::time::sleep(Duration::from_millis(80))=>{} }
                }
            })
        } else {
            tokio::spawn(serve_accounts(cfg, dbfile, Some(relay), rx))
        };
        timeout(Duration::from_secs(6), async {
            while tokio::net::TcpStream::connect(bind).await.is_err() {
                ensure!(!task.is_finished(), "fixture server stopped");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        Ok(Self {
            server: format!("wss://{bind}"),
            ca,
            email,
            password,
            task,
            stop,
        })
    }
    pub(super) async fn host_services(
        &self,
        root: &Path,
    ) -> Result<(
        AppConfig,
        corelib::device_book::Service,
        corelib::device_book::Service,
    )> {
        let gui = profile(root, "gui");
        let protected = profile(root, "protected");
        let invite = account_client::enroll(
            &gui,
            &self.server,
            Some(&self.ca),
            &self.email,
            &self.password,
        )
        .await?;
        let owner = enrollment::import(&gui.at("device-trust"), &invite, true)?;
        let daemon = enrollment::import(&protected.at("device-trust"), &invite, true)?;
        TrustStore::open(protected.at("device-trust"))?;
        Ok((protected, owner, daemon))
    }
    pub(super) async fn shutdown(self) {
        self.stop.send_replace(true);
        self.task.await.unwrap().unwrap();
    }
}
pub(super) fn settings(service: &corelib::device_book::Service) -> internet::Settings {
    internet::Settings {
        device: service.published_name.clone(),
        server: service.address.clone(),
        server_ca: service.certificate.clone(),
        server_token: service.token_file.clone(),
        device_auth: true,
        ..Default::default()
    }
}
pub(super) async fn run() -> Result<()> {
    let root = PathBuf::from(
        std::env::var_os("ECLIPSE_BROWSER_ACCOUNT_FIXTURE").context("missing test directory")?,
    );
    ensure!(
        root.is_absolute() && root.is_dir() && root.read_dir()?.next().is_none(),
        "fixture needs an existing empty absolute directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            root.metadata()?.permissions().mode() & 0o077 == 0,
            "fixture directory must be private"
        );
    }
    let page = std::env::var("ECLIPSE_BROWSER_WEB_URL")?;
    let app = url::Url::parse(&page)?.origin().ascii_serialization();
    let lab = Lab::new(&root, &app).await?;
    let (protected, owner, daemon) = lab.host_services(&root).await?;
    let (approvals, mut requests) = mpsc::unbounded_channel();
    let store = TrustStore::open(protected.at("device-trust"))?;
    let media = store.card("Synthetic host").id();
    let access = Arc::new(Access {
        name: "Synthetic browser fixture".into(),
        store,
        pairing: Arc::new(PairingControl::new(approvals)),
        sessions: Arc::new(SessionGate::default()),
    });
    let (stop, rx) = watch::channel(false);
    let (status, mut ready) = watch::channel(EndpointStatus::Starting);
    let (progress, _) = watch::channel(native::HostStatus::Starting);
    let controlled = std::env::var_os("ECLIPSE_BROWSER_FIXTURE_CONTROL").is_some();
    let source = if controlled {
        #[cfg(target_os = "linux")]
        {
            owned_display::check(&std::env::var("DISPLAY")?)?;
            ensure!(!uu_capture::uses_wayland(), "control fixture requires its Xvfb desktop");
            native::CaptureSource::Desktop { initial_monitor: None }
        }
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("control fixture requires an owned Linux Xvfb desktop");
    } else {
        native::CaptureSource::Synthetic { width: 320, height: 180, fps: 30 }
    };
    let sharing = native::SharingConfig {
        codec: native::VideoCodec::H264,
        video_policy: None,
        encoder_tuning: Default::default(),
        session: None,
        rate_control: Default::default(),
        source,
        fps: 30,
        bitrate_kbps: 600,
        encoder: native::EncoderPreference::Software,
        session_limit: None,
        allow_input: controlled,
        audio: Some(native::AudioSource::Synthetic),
        clipboard: None,
    };
    let hosting = tokio::spawn(corelib::device_internet::listen(
        settings(&daemon),
        protected,
        sharing,
        access,
        rx,
        status,
        progress,
        None,
    ));
    timeout(
        Duration::from_secs(10),
        ready.wait_for(|s| matches!(s, EndpointStatus::Ready)),
    )
    .await??;
    let profile = if controlled {
        Some(account_client::BrowserShareProfile {
            monitor: Some(native::monitors()?.into_iter().next().context("fixture monitor not found")?.name),
            bounds: Some([640, 360]),
            fps: Some(30),
            bitrate: Some(account_client::BrowserShareBitrate { target_kbps: 1600, peak_kbps: None }),
            control: true,
        })
    } else { None };
    let link = match &profile {
        Some(profile) => account_client::create_browser_share(&owner, &page, 180, profile.clone()).await?,
        None => account_client::create_browser_link(&owner, &page, 600).await?,
    };
    let ready_doc = serde_json::json!({"server":lab.server,"email":lab.email,"password":lab.password.as_str(),"target":owner.published_name,"host":media,"link":link.url.as_str(),"web_origin":app});
    private_write(&root.join("ready.json"), &serde_json::to_vec(&ready_doc)?)?;
    let until = tokio::time::Instant::now() + Duration::from_secs(600);
    let mut waiting = None;
    while tokio::time::Instant::now() < until && !root.join("stop").exists() {
        if root.join("revoke").exists() && !root.join("revoked").exists() {
            account_client::revoke_browser_link(&owner, Some(link.id)).await?;
            private_write(&root.join("revoked"), b"ok")?;
        }
        if let Some(profile) = profile.as_ref().filter(|_| {
            root.join("expire-link").exists() && !root.join("expiring-link").exists()
        }) {
            let link = account_client::create_browser_share(&owner, &page, 12, profile.clone()).await?;
            private_write(&root.join("expiring-link"), link.url.as_bytes())?;
        }
        if waiting.is_none() {
            waiting = requests.try_recv().ok();
        }
        if root.join("pair-code").exists() && waiting.is_some() {
            let code = std::fs::read_to_string(root.join("pair-code"))?;
            std::fs::remove_file(root.join("pair-code"))?;
            let approval = PairApproval::new(code.trim(), Permissions::VIEW)?;
            let request = waiting.take().unwrap();
            let _ = request.respond.send(Some(approval));
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    stop.send_replace(true);
    timeout(Duration::from_secs(10), hosting).await??;
    lab.shutdown().await;
    Ok(())
}

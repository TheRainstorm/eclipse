use super::*;
use crate::{
    device_auth::{PairApproval, PairingControl, PairingDisplay},
    device_trust::{Permissions, TrustStore},
    media::{frame_channel, MediaStats},
    native, native_lan,
    shared_host::Access,
};
use std::sync::{atomic::Ordering, Arc};
use tokio::sync::{mpsc, watch};

fn sample() -> Snapshot {
    serde_json::from_value(serde_json::json!({
        "state":"Running",
        "self":{"id":"a","name":"A","dns":"","ips":["100.90.0.3"],"online":true},
        "peers":[{"id":"b","name":"B","dns":"","ips":["100.90.0.4"],"online":true},
                 {"id":"c","name":"B","dns":"","ips":["100.90.0.5"],"online":true}]
    }))
    .unwrap()
}

#[test]
fn route_stays_with_the_selected_node_and_never_uses_a_physical_address() {
    let mut view = sample();
    let old = "100.90.0.5:48998".parse().unwrap();
    assert_eq!(
        view.resolve(old, Some("b")).unwrap().to_string(),
        "100.90.0.4:48998"
    );
    assert_eq!(view.resolve(old, None).unwrap(), old);
    assert!(view.resolve(old, Some("missing")).is_err());
    assert!(view
        .resolve("192.0.2.20:48998".parse().unwrap(), Some("b"))
        .is_err());
    view.state = "NeedsLogin".into();
    assert!(view.resolve(old, None).is_err());
    for (ip, valid) in [
        ("100.63.255.255", false),
        ("100.64.0.1", true),
        ("100.127.255.254", true),
        ("100.128.0.1", false),
        ("fd7a:115c:a1e0::1", true),
        ("fd7a:115c:a1e1::1", false),
        ("::ffff:100.90.0.4", false),
    ] {
        assert_eq!(tailnet_ip(ip.parse().unwrap()), valid);
    }
}

#[test]
fn login_is_explicit_and_links_and_peer_addresses_are_not_debug_output() {
    let mut view = sample();
    view.state = "NeedsLogin".into();
    view.url = Some("https://login.tailscale.com/a/example".into());
    assert!(view.login_url().is_some());
    let debug = format!("{view:?}");
    assert!(!debug.contains("example") && !debug.contains("100.90."));
    view.sanitize(Operation::Status);
    assert!(view.login_url().is_none());
    for bad in [
        "file:///example",
        "https://login.tailscale.com.invalid/a",
        "https://name@login.tailscale.com/a",
        "http://login.tailscale.com/a",
    ] {
        view.url = Some(bad.into());
        assert!(view.login_url().is_none());
    }
}

#[test]
fn snapshot_starting_covers_nostate_starting_and_addressless_running() {
    let mut view = sample();
    assert!(view.running() && !view.starting());
    view.node.ips.clear();
    assert!(!view.running() && view.starting());
    view.state = "NoState".into();
    assert!(!view.running() && view.starting());
    view.state = "Starting".into();
    assert!(!view.running() && view.starting());
    view.state = "NeedsLogin".into();
    assert!(!view.running() && !view.starting());
    view.state = "NeedsMachineAuth".into();
    assert!(!view.running() && !view.starting());
}

#[test]
fn client_endpoint_debug_redacts_secret_and_default_mode_is_embedded() {
    assert_eq!(Mode::default(), Mode::Embedded);
    let ep = ClientEndpoint {
        port: 49123,
        key: zeroize::Zeroizing::new("ab".repeat(32)),
    };
    let debug = format!("{ep:?}");
    assert!(debug.contains("49123"));
    assert!(!debug.contains("abab"));
}

#[tokio::test]
async fn uninitialized_embedded_status_reports_signed_out_without_creating_state() {
    let root = std::env::temp_dir().join(format!("eclipse-ts-uninit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    assert!(!embedded_initialized(&root));
    let view = query(&root, Mode::Embedded, Operation::Status)
        .await
        .unwrap();
    assert_eq!(view.state, "NeedsLogin");
    assert!(!view.running() && !view.starting());
    assert!(!root.join("tailscale").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

// Started only by the Go test's private control server. No machine profile,
// physical display, audio device, real account, or input injection is involved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the two local tsnet nodes from TestEclipseStream"]
async fn encrypted_stream_on_private_tailnet() -> Result<()> {
    let root = std::path::PathBuf::from(
        std::env::var_os("ECLIPSE_TEST_TAILNET").context("no test nodes")?,
    );
    let host = root.join("host");
    let viewer = root.join("viewer");
    for base in [&host, &viewer] {
        ensure!(
            base.join("tailscale/endpoint.json").is_file(),
            "missing fixture node"
        );
    }
    let (tx, mut requests) = mpsc::unbounded_channel();
    let access = Arc::new(Access {
        store: TrustStore::open(host.join("trust"))?,
        name: "Test".into(),
        pairing: Arc::new(PairingControl::new(tx)),
        sessions: Arc::default(),
    });
    let mut config = native_lan::Config {
        encoder_tuning: Default::default(),
        video_policy: None,
        codec: Default::default(),
        rate_control: Default::default(),
        name: "Generated host".into(),
        bind: "0.0.0.0:48998".parse()?,
        discovery_bind: None,
        data_dir: host.join("native-lan"),
        source: native::CaptureSource::Synthetic {
            width: 160,
            height: 96,
            fps: 30,
        },
        fps: 30,
        bitrate_kbps: 600,
        encoder: native::EncoderPreference::Software,
        allow_input: false,
        audio: None,
        clipboard: None,
    };
    let (stop, rx) = watch::channel(false);
    let (events, _events) = mpsc::unbounded_channel();
    // An isolated system-adapter fixture may substitute one of the two
    // private nodes. Require the exact generated identity and address.
    #[derive(serde::Deserialize)]
    struct SystemNode {
        role: String,
        id: String,
        ip: IpAddr,
    }
    let system = root.join("fixture-system.json");
    let mut role = None;
    if system.try_exists()? {
        let fixture: SystemNode = serde_json::from_slice(&std::fs::read(system)?)?;
        let status = query(&root, Mode::System, Operation::Status).await?;
        ensure!(
            status.running()
                && status.node.id == fixture.id
                && status.node.ips.contains(&fixture.ip)
        );
        ensure!(
            status.node.name == "fixture-system"
                && matches!(fixture.role.as_str(), "host" | "viewer")
        );
        config.bind.set_ip(fixture.ip);
        role = Some(fixture.role);
    }
    let (server, handle) = if role.as_deref() == Some("host") {
        native_lan::Server::bind_with_access(config, rx, events, access).await?
    } else {
        native_lan::Server::bind_tailnet(
            config,
            rx,
            events,
            access,
            Bridge::open(&host).await?,
            Default::default(),
        )
        .await?
    };
    let address = server.address()?;
    ensure!(tailnet_ip(address.ip()));
    let serving = tokio::spawn(server.run());
    let mode = if role.as_deref() == Some("viewer") {
        Mode::System
    } else {
        Mode::Embedded
    };
    let route = Authority::resolve(&viewer, mode, address, None).await?;
    let store = TrustStore::open(viewer.join("trust"))?;
    let display = PairingDisplay::default();
    let endpoint = address.to_string();
    let connect = |expected: Option<String>, media| {
        let (endpoint, store, display, route) = (&endpoint, &store, &display, &route);
        async move {
            native_lan::connect_route(
                endpoint,
                store,
                "Generated viewer",
                expected.as_deref(),
                None,
                media,
                display,
                Default::default(),
                Some(route),
            )
            .await
        }
    };
    handle.allow_pairing();
    let approve = async {
        let req = requests.recv().await.context("missing pairing request")?;
        let code = loop {
            if let Some(code) = display.code() {
                break code;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        req.respond
            .send(Some(PairApproval::new(&code, Permissions::CONTROL)?))
            .map_err(|_| anyhow::anyhow!("request retired"))?;
        Ok::<_, anyhow::Error>(())
    };
    let (paired, ()) = timeout(Duration::from_secs(30), async {
        tokio::try_join!(connect(None, false), approve)
    })
    .await??;
    handle.close_pairing();
    let id = paired.peer.id();
    assert!(connect(Some("ff".repeat(32)), true).await.is_err());
    for _attempt in 0..2 {
        let session = connect(Some(id.clone()), true)
            .await?
            .media
            .context("missing media")?;
        assert_eq!(session.address(), address);
        let (frames, _receiver) = frame_channel();
        let stats = Arc::new(MediaStats::default());
        let (close, rx) = watch::channel(false);
        let mut viewing = tokio::spawn(session.view(frames, stats.clone(), rx, None));
        timeout(Duration::from_secs(20), async {
            while stats.decoded_total.load(Ordering::Acquire) < 10
                || !stats.file_transfer.available()
            {
                tokio::select! {
                    result=&mut viewing=>{result??;bail!("stream stopped too early")},
                    _=tokio::time::sleep(Duration::from_millis(30))=>{}
                }
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert_eq!(stats.errors.load(Ordering::Acquire), 0);
        assert!(!stats.file_transfer.direct_active());
        #[cfg(target_os = "linux")]
        {
            use crate::file_transfer::{default_receive_dir, TransferStatus};
            let directory = root.join("downloads");
            ensure!(
                default_receive_dir() == directory,
                "fixture does not own receive directory"
            );
            let name = format!("payload-{_attempt}.bin");
            let bytes: Vec<_> = (0..192 * 1024).map(|i| (i % 251) as u8).collect();
            let source = viewer.join(&name);
            std::fs::write(&source, &bytes)?;
            let id = stats.file_transfer.send_file(source)?;
            timeout(Duration::from_secs(12), async {
                loop {
                    let transfer = stats.file_transfer.transfer(id).context("lost transfer")?;
                    if transfer.status.is_terminal() {
                        ensure!(
                            matches!(transfer.status, TransferStatus::Completed { .. }),
                            "transfer failed"
                        );
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            assert!(std::fs::read(directory.join(name))? == bytes);
        }
        close.send_replace(true);
        timeout(Duration::from_secs(10), viewing).await???;
    }
    handle.revoke(&store.card("viewer").id())?;
    assert!(connect(Some(id), true).await.is_err());
    stop.send_replace(true);
    timeout(Duration::from_secs(10), serving).await???;
    if role.is_none() {
        isolated_host_entrance(&host, &viewer).await?;
    }
    Ok(())
}

async fn isolated_host_entrance(host: &Path, viewer: &Path) -> Result<()> {
    use crate::{
        device_book::Book,
        device_internet::EndpointStatus,
        host_runtime::{prepare, EndpointIdentity},
        Config,
    };
    let runtime = Config {
        data_dir: host.join("profile"),
        state_dir: host.to_owned(),
        signaling_host: String::new(),
    };
    let trust = TrustStore::open(runtime.at("device-trust"))?;
    let mut book = Book::default();
    book.sharing.control = false;
    book.sharing.audio = false;
    book.sharing.ip_enabled = false;
    book.sharing.tailscale_enabled = true;
    let tcp = std::net::TcpListener::bind("127.0.0.1:0")?;
    let udp = std::net::UdpSocket::bind("127.0.0.1:0")?;
    let port = tcp.local_addr()?.port();
    let discovery = udp.local_addr()?;
    book.sharing.service_port = port;
    book.sharing.discovery_port = discovery.port();
    let prepared = prepare(runtime, book, trust, None, || Ok(()), |_| {})?;
    ensure!(
        prepared.endpoints.len() == 1
            && prepared.endpoints[0].identity == EndpointIdentity::Tailscale
    );
    let mut status = prepared.endpoints[0].state.clone();
    drop((tcp, udp));
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(prepared.runner.run_with_startup(rx, |_| Ok(None)));
    timeout(
        Duration::from_secs(10),
        status.wait_for(|s| *s == EndpointStatus::Ready),
    )
    .await??;
    // The selected ports must still be free on physical interfaces.
    let _tcp = std::net::TcpListener::bind(("127.0.0.1", port))?;
    let _udp = std::net::UdpSocket::bind(discovery)?;
    let view = query(viewer, Mode::Embedded, Operation::Status).await?;
    let node = &view.peers[0];
    let route = Authority::resolve(
        viewer,
        Mode::Embedded,
        SocketAddr::new(node.ips[0], port),
        Some(&node.id),
    )
    .await?;
    let (stream, _) = route.connect().await?;
    drop(stream);
    stop.send_replace(true);
    timeout(Duration::from_secs(10), task).await???;
    ensure!(*status.borrow() == EndpointStatus::Stopped);
    Ok(())
}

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
    let config = native_lan::Config {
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
    let (server, handle) = native_lan::Server::bind_tailnet(
        config,
        rx,
        events,
        access,
        Bridge::open(&host).await?,
        Default::default(),
    )
    .await?;
    let address = server.address()?;
    ensure!(tailnet_ip(address.ip()));
    let serving = tokio::spawn(server.run());
    let route = Authority::resolve(&viewer, Mode::Embedded, address, None).await?;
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
    for attempt in 0..2 {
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
            let name = format!("payload-{attempt}.bin");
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
    Ok(())
}

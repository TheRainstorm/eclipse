//! Only owned loopback listeners. Desktop tests require a private Xvfb.
use super::*;
use super::store::Device;
use crate::device_auth::PairApproval;
use crate::device_trust::{Permissions,TrustStore};
use std::sync::atomic::Ordering;

#[cfg(target_os = "linux")]
#[path = "../../../tools/native/owned_display.rs"]
mod owned_display;

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires tools/native/input_smoke.py owned_display"]
async fn one_way_control_loss_renews_only_the_affected_stream() {
    use crate::capabilities::Capability;
    use crate::native_input::InputCommand;
    use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};

    async fn wait_for(description: &str, check: impl Fn() -> bool) {
        timeout(Duration::from_secs(16), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }).await.unwrap_or_else(|_| panic!("timed out waiting for {description}"));
    }

    let display = std::env::var("DISPLAY").unwrap();
    owned_display::check(&display).unwrap();
    let (x11, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = x11.setup().roots[screen].root;
    let code = uu_input::KeyCode(4).mapping().unwrap().xkb as usize;
    let key_down = || x11.query_keymap().unwrap().reply().unwrap().keys[code / 8] & (1 << (code % 8)) != 0;
    let cursor = || x11.query_pointer(root).unwrap().reply().unwrap().root_x;
    let directory = std::env::temp_dir().join(format!("eclipse-recovery-{}", uuid::Uuid::new_v4()));
    let mut host = Fixture::with_source(directory, None, native::CaptureSource::Desktop {
        initial_monitor: None,
    }, true).await;
    let device = host.pair("viewer").await;
    let sessions = host.handle.state.access.sessions.clone();
    let open = async |focused| {
        let invitation = connect(&device, &host.trust("viewer")).await.unwrap();
        let (frames, receiver) = crate::media::frame_channel();
        let stats = Arc::new(crate::media::MediaStats::default());
        let (stop, rx) = watch::channel(false);
        let (input, events) = crate::native_input::channel(focused);
        let task = tokio::spawn(invitation.view(frames, stats.clone(), rx, Some(events)));
        wait_for("first frame, control and catalog", || {
            stats.decoded_total.load(Ordering::Acquire) > 3
                && stats.rtt_updated_ms.load(Ordering::Acquire) > 0
                && stats.native_displays.catalog_epoch() > 0
                && stats.capabilities.allows(Capability::Input) == focused
        }).await;
        (stats, input, receiver, stop, task)
    };
    let (first, input, _frames, stop, task) = open(true).await;
    let id = sessions.sessions()[0].0.clone();
    let source = sessions.session_control_snapshot(&id).unwrap().display.unwrap();
    let (second, _other, _second_frames, stop_other, other_task) = open(false).await;
    let first_epoch = first.native_media_epoch.load(Ordering::Acquire);
    let second_epoch = second.native_media_epoch.load(Ordering::Acquire);
    let active = sessions.sessions();
    assert_eq!(active.len(), 2);

    let key = |pressed| InputCommand::Key { usage: 4, pressed };
    input.send(key(true)).unwrap();
    wait_for("key down", &key_down).await;
    let peer = first.udp_diagnostics.lock().unwrap().upgrade().unwrap();
    peer.drop_inbound_data.store(true, Ordering::Release);
    let before = first.decoded_total.load(Ordering::Acquire);
    input.set_enabled(false);
    wait_for("loss of focus releases the host key", || !key_down()
        && !first.capabilities.allows(Capability::Input)).await;
    input.set_enabled(true);
    let echo = first.rtt_updated_ms.load(Ordering::Acquire);
    let other_echo = second.rtt_updated_ms.load(Ordering::Acquire);
    wait_for("video still advancing", || first.decoded_total.load(Ordering::Acquire) > before + 60).await;
    assert_eq!(first.control_open.load(Ordering::Acquire), 1);
    assert_eq!(first.rtt_updated_ms.load(Ordering::Acquire), echo);
    assert!(!first.capabilities.allows(Capability::Input));
    let limited = crate::device_trust::InputPermissions { keyboard: false, mouse: true, gamepad: false };
    sessions.set_session_input(&id, limited).unwrap();
    input.send(key(true)).unwrap();
    let stale_x = cursor();
    input.send(InputCommand::Absolute {x:0,y:0}).unwrap();
    wait_for("a fresh grant on the same authorized connection", || {
        first.native_media_epoch.load(Ordering::Acquire) > first_epoch
            && first.rtt_updated_ms.load(Ordering::Acquire) > echo
            && first.native_displays.catalog_epoch() == first.native_media_epoch.load(Ordering::Acquire)
            && first.capabilities.allows(Capability::Input)
    }).await;
    assert_eq!(first.control_renewals.load(Ordering::Acquire), 1);
    assert_eq!(sessions.sessions(), active);
    let now = sessions.session_control_snapshot(&id).unwrap();
    assert_eq!(now.display, Some(source));
    assert_eq!(now.input, limited);
    assert_eq!(cursor(), stale_x);
    assert!(!key_down());
    assert_eq!(second.native_media_epoch.load(Ordering::Acquire), second_epoch);
    assert!(second.rtt_updated_ms.load(Ordering::Acquire) > other_echo);
    assert_eq!(second.control_renewals.load(Ordering::Acquire), 0);
    input.send(key(true)).unwrap();
    input.send(InputCommand::Absolute {x:0,y:0}).unwrap();
    wait_for("fresh mouse input", || cursor() == 0).await;
    assert!(!key_down());
    sessions.set_session_input(&id, crate::device_trust::InputPermissions { keyboard: true, ..limited }).unwrap();
    input.send(key(true)).unwrap();
    wait_for("new keyboard grant", &key_down).await;
    input.send(key(false)).unwrap();
    wait_for("key up", || !key_down()).await;
    stop.send_replace(true);
    stop_other.send_replace(true);
    for task in [task, other_task] {
        timeout(Duration::from_secs(8), task).await.unwrap().unwrap().unwrap();
    }
    host.finish().await;
}

#[tokio::test]
async fn native_lan_port_conflicts_are_actionable_and_custom_discovery_advertises_service_port() {
    let root = std::env::temp_dir().join(format!("eclipse-port-test-{}", uuid::Uuid::new_v4()));
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (stop, rx) = watch::channel(false);
    let (events, mut incoming) = mpsc::unbounded_channel();
    let mut config = Config {encoder_tuning:Default::default(),video_policy:None,codec:Default::default(),rate_control:Default::default(),
        name: "Port fixture".into(), bind: address,
        discovery_bind: Some(udp.local_addr().unwrap()), data_dir: root.clone(),
        source: native::CaptureSource::Synthetic { width:64, height:64, fps:30 },
        fps:30, bitrate_kbps:300, encoder:native::EncoderPreference::Software,
        allow_input:false, audio:None, clipboard:None,
    };
    let error = Server::bind(config.clone(), rx.clone(), events.clone()).await.err().unwrap();
    let message = format!("{error:#}");
    assert!(message.contains(&format!("TCP {}", address.port())));
    assert!(message.contains("更换服务端口"));
    drop(tcp);
    let (server, handle) = Server::bind(config.clone(), rx.clone(), events.clone()).await.unwrap();
    assert_eq!(server.address().unwrap(), address);
    assert!(server.discovery.is_none(), "UDP conflict must keep manual TCP connection available");
    match incoming.recv().await.unwrap() {
        Event::Warning(message) => {
            assert!(message.contains(&format!("UDP {}", udp.local_addr().unwrap().port())));
            assert!(message.contains(&format!("IP:{}", address.port())));
        }
        _ => panic!("discovery failure must be visible"),
    }
    drop(server); drop(handle); drop(udp);
    config.discovery_bind = Some("127.0.0.1:0".parse().unwrap());
    let (server, handle) = Server::bind(config, rx, events).await.unwrap();
    let discovery = server.discovery.as_ref().unwrap().local_addr().unwrap();
    let task = tokio::spawn(server.run());
    let found = crate::native_discovery::discover(&[discovery], Duration::from_millis(150)).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].address.port(), address.port());
    stop.send_replace(true);
    timeout(Duration::from_secs(3), task).await.unwrap().unwrap().unwrap();
    drop(handle);
    std::fs::remove_dir_all(root).unwrap();
}

struct Fixture {
    root: Option<PathBuf>,
    handle: Handle,
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<Result<()>>>,
    events: mpsc::UnboundedReceiver<Event>,
    endpoint: String,
}
impl Fixture {
    async fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("eclipse-lan-fixture-{}", uuid::Uuid::new_v4()));
        Self::at(root).await
    }
    async fn at(root: PathBuf) -> Self {
        Self::configured(root, None).await
    }
    async fn configured(root: PathBuf, clipboard: Option<ClipboardFactory>) -> Self {
        Self::with_source(root, clipboard, native::CaptureSource::Synthetic {
            width: 64, height: 64, fps: 30,
        }, false).await
    }
    async fn with_source(root: PathBuf, clipboard: Option<ClipboardFactory>, source: native::CaptureSource, allow_input: bool) -> Self {
        let (stop, rx) = watch::channel(false);
        let (events, event_rx) = mpsc::unbounded_channel();
        let config = Config {encoder_tuning:Default::default(),video_policy:None,codec:Default::default(),rate_control:Default::default(),
            name: "Generated fixture".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            discovery_bind: None,
            data_dir: root.clone(),
            source,
            fps: 30,
            bitrate_kbps: 300,
            encoder: native::EncoderPreference::Software,
            allow_input,
            audio: None,
            clipboard,
        };
        let (server, handle) = Server::bind(config, rx, events).await.unwrap();
        let endpoint = server.address().unwrap().to_string();
        let task = tokio::spawn(server.run());
        Self {
            root: Some(root),
            handle,
            stop,
            task: Some(task),
            events: event_rx,
            endpoint,
        }
    }
    async fn pairing(&mut self) -> PairingRequest {
        timeout(Duration::from_secs(3), async {
            loop {
                if let Some(Event::Pairing(request)) = self.events.recv().await {
                    return request;
                }
            }
        })
        .await
        .unwrap()
    }
    fn trust(&self,id:&str)->PathBuf {self.root.as_ref().unwrap().join("viewers").join(id)}
    async fn pair(&mut self, id:&str)->Device {
        assert!(inspect(&self.endpoint).await.unwrap().pairing_open);
        let endpoint=self.endpoint.clone(); let dir=self.trust(id);
        let (progress,mut codes)=mpsc::unbounded_channel();
        let client=tokio::spawn(async move{pair(&endpoint,&dir,"Generated viewer",progress).await});
        let request=self.pairing().await;
        let code=timeout(Duration::from_secs(3),codes.recv()).await.unwrap().unwrap();
        request.respond.send(Some(PairApproval::new(&code,Permissions::CONTROL).unwrap())).ok().unwrap();
        client.await.unwrap().unwrap()
    }
    async fn finish(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(root) = self.root.take() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

#[tokio::test]
async fn wss_pairing_and_pinned_device_auth_start_generated_media() {
    let mut host = Fixture::new().await;
    let client_id = uuid::Uuid::new_v4().to_string();
    let device = host.pair(&client_id).await;
    assert_eq!(host.handle.clients().len(), 1);
    let invitation = connect(&device, &host.trust(&client_id)).await.unwrap();
    assert!(invitation.address().ip().is_loopback());
    let (frames, _receiver) = crate::media::frame_channel();
    let stats = Arc::new(crate::media::MediaStats::default());
    let (stop, rx) = watch::channel(false);
    let measured = stats.clone();
    let viewing =
        tokio::spawn(async move { invitation.view(frames,measured,rx,None).await });
    timeout(Duration::from_secs(10), async {
        while stats.decoded_total.load(Ordering::Acquire) < 8 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(stats.errors.load(Ordering::Acquire), 0);
    let session_id = timeout(Duration::from_secs(3), async {
        let mut session_id = None;
        loop {
            match host.events.recv().await.unwrap() {
                Event::SessionStarted { id, client } => {
                    assert_eq!(client, TrustStore::open(host.trust(&client_id)).unwrap().card("viewer").id());
                    session_id = Some(id);
                }
                Event::SessionProgress {
                    id,
                    status:
                        native::HostStatus::Streaming {
                            width,
                            height,
                            fps,
                            encoder,
                            ..
                        },
                } => {
                    assert_eq!(session_id.as_deref(), Some(id.as_str()));
                    assert_eq!((width, height, fps), (64, 64, 30));
                    assert!(encoder.starts_with("openh264"));
                    break id;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    host.handle.stop_session();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(Event::SessionEnded(id)) = host.events.recv().await {
                assert_eq!(id, session_id);
                break;
            }
        }
    })
    .await
    .unwrap();
    // Stopping capture retains the persistent listener and pairing grant.
    assert_eq!(host.handle.clients().len(), 1);
    assert!(connect(&device, &host.trust(&client_id)).await.is_ok());
    stop.send_replace(true);
    timeout(Duration::from_secs(5), viewing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    host.finish().await;
}
#[tokio::test]
async fn pairing_requires_host_approval_and_rejection_does_not_create_authorization() {
    let mut host = Fixture::new().await;
    host.handle.close_pairing();
    let id = uuid::Uuid::new_v4().to_string();
    let (progress, _codes) = mpsc::unbounded_channel();
    assert!(pair(&host.endpoint, &host.trust(&id), "Generated", progress)
        .await
        .is_err());
    host.handle.allow_pairing();
    let target = host.endpoint.clone();
    let (progress, _codes) = mpsc::unbounded_channel();
    let dir=host.trust(&id);
    let client = tokio::spawn(async move { pair(&target, &dir, "Generated", progress).await });
    let request = host.pairing().await;
    request.respond.send(None).ok().unwrap();
    assert!(client.await.unwrap().is_err());
    assert!(host.handle.clients().is_empty());
    host.finish().await;
}
#[tokio::test]
async fn wrong_identity_certificate_and_revocation_are_rejected() {
    let mut host=Fixture::new().await;
    let dir=host.trust("viewer");let device=host.pair("viewer").await;
    let mut wrong=device.clone();wrong.peer_id=Some("ab".repeat(32));
    assert!(connect(&wrong,&dir).await.is_err());
    let other=Fixture::new().await;let mut changed=device.clone();changed.endpoint=other.endpoint.clone();
    assert!(connect(&changed,&dir).await.is_err());
    assert!(other.handle.clients().is_empty());
    let viewer=TrustStore::open(&dir).unwrap().card("viewer").id();
    host.handle.revoke(&viewer).unwrap();host.handle.close_pairing();
    assert!(connect(&device,&dir).await.is_err());
    assert!(host.handle.clients().is_empty());
    other.finish().await;host.finish().await;
}

#[tokio::test]
async fn stopping_host_cancels_pending_confirmation_promptly() {
    let mut host = Fixture::new().await;
    host.handle.allow_pairing();
    let endpoint = host.endpoint.clone();
    let id = uuid::Uuid::new_v4().to_string();
    let (progress, _codes) = mpsc::unbounded_channel();
    let dir=host.trust(&id);
    let client = tokio::spawn(async move { pair(&endpoint, &dir, "Generated", progress).await });
    let request = host.pairing().await;
    host.stop.send_replace(true);
    let result = timeout(Duration::from_secs(3), client)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    drop(request);
    host.finish().await;
}

#[tokio::test]
async fn saved_pairing_survives_server_restart_and_more_than_four_sessions() {
    let mut host = Fixture::new().await;
    let id = uuid::Uuid::new_v4().to_string();
    let mut device = host.pair(&id).await;
    let root = host.root.take().unwrap();
    host.finish().await;
    let host = Fixture::at(root).await;
    device = verify_address(&device, &host.endpoint).await.unwrap();
    assert!(inspect(&device.endpoint).await.unwrap().pairing_open);
    let dir=host.trust(&id);
    for _ in 0..6 {
        let session=connect(&device,&dir).await.unwrap();
        drop(session);
        timeout(Duration::from_secs(8),async{while !host.handle.state.active.lock().unwrap().is_empty(){tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
    }
    host.handle.revoke(&TrustStore::open(&dir).unwrap().card("viewer").id()).unwrap();
    host.handle.close_pairing();
    assert!(connect(&device,&dir).await.is_err());
    host.finish().await;
}

#[tokio::test]
async fn new_address_must_prove_the_saved_identity_without_starting_a_session() {
    let mut host = Fixture::new().await;
    let id = uuid::Uuid::new_v4().to_string();
    let device = host.pair(&id).await;
    let other = Fixture::new().await;
    assert!(verify_address(&device, &other.endpoint).await.is_err());
    let updated = verify_address(&device, &host.endpoint).await.unwrap();
    assert_eq!(updated.certificate, device.certificate);
    assert_eq!(updated.peer_id, device.peer_id);
    assert!(host.handle.state.active.lock().unwrap().is_empty());
    assert!(other.handle.clients().is_empty());
    other.finish().await;
    host.finish().await;
}

#[tokio::test]
async fn human_confirmation_is_not_limited_by_the_short_rpc_read_timeout() {
    let mut host = Fixture::new().await;
    host.handle.allow_pairing();
    let endpoint = host.endpoint.clone();
    let id = uuid::Uuid::new_v4().to_string();
    let (progress, mut codes) = mpsc::unbounded_channel();
    let dir=host.trust(&id);
    let client =
        tokio::spawn(async move { pair(&endpoint, &dir, "Generated viewer", progress).await });
    let request = host.pairing().await;
    let code=codes.recv().await.unwrap();
    tokio::time::sleep(IO_WAIT + Duration::from_millis(200)).await;
    request.respond.send(Some(PairApproval::new(&code,Permissions::VIEW).unwrap())).ok().unwrap();
    assert!(client.await.unwrap().is_ok());
    host.finish().await;
}

#[tokio::test]
async fn clipboard_is_opt_in_and_reconnect_creates_an_isolated_fresh_backend() {
    use crate::{capabilities::Capability, clipboard::Clipboard};
    let created = Arc::new(Mutex::new(Vec::<Arc<Clipboard>>::new()));
    let instances = created.clone();
    let factory: ClipboardFactory = Arc::new(move |_id| {
        let state = Arc::new(Clipboard::default());
        state.enabled.store(true, Ordering::Release);
        state.available.store(true, Ordering::Release);
        instances.lock().unwrap().push(state.clone());
        Ok(state)
    });
    let root = std::env::temp_dir().join(format!("eclipse-lan-clipboard-{}", uuid::Uuid::new_v4()));
    let mut host = Fixture::configured(root, Some(factory)).await;
    let id = uuid::Uuid::new_v4().to_string();
    let device = host.pair(&id).await;
    for round in 0..2 {
        let invite = connect(&device, &host.trust(&id)).await.unwrap();
        let source = created.lock().unwrap()[round].clone();
        if round > 0 {
            assert!(!Arc::ptr_eq(&source, &created.lock().unwrap()[round - 1]));
        }
        let stats = Arc::new(crate::media::MediaStats::default());
        stats.clipboard.available.store(true, Ordering::Release);
        let (frames, _receiver) = crate::media::frame_channel();
        let (stop, rx) = watch::channel(false);
        let measured = stats.clone();
        let client = tokio::spawn(async move { invite.view(frames, measured, rx, None).await });
        timeout(Duration::from_secs(6), async {
            while !stats.capabilities.allows(Capability::Clipboard)
                || stats.decoded_total.load(Ordering::Acquire) < 8
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !source.ready(),
            "host permission alone cannot activate clipboard"
        );
        stats.clipboard.enabled.store(true, Ordering::Release);
        stats.clipboard.active.store(true, Ordering::Release);
        timeout(Duration::from_secs(5), async {
            while !source.ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            loop {
                *stats.clipboard.local.lock().unwrap() = Some("generated viewer text 中文".into());
                if source.remote.lock().unwrap().as_ref().and_then(crate::clipboard::Content::as_text) == Some("generated viewer text 中文")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            loop {
                *source.local.lock().unwrap() = Some("generated host text".into());
                if stats.clipboard.remote.lock().unwrap().as_ref().and_then(crate::clipboard::Content::as_text) == Some("generated host text")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(stats.errors.load(Ordering::Acquire), 0);
        stop.send_replace(true);
        timeout(Duration::from_secs(5), client)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(Event::SessionEnded(_)) = host.events.recv().await {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(source.stopped.load(Ordering::Acquire));
        assert!(source.local.lock().unwrap().is_none() && source.remote.lock().unwrap().is_none());
    }
    assert_eq!(created.lock().unwrap().len(), 2);
    host.finish().await;
}

#[tokio::test]
async fn clipboard_backend_failure_releases_the_session_slot_without_creating_a_media_listener() {
    let root = std::env::temp_dir().join(format!(
        "eclipse-lan-clipboard-fail-{}",
        uuid::Uuid::new_v4()
    ));
    let factory: ClipboardFactory = Arc::new(|_| anyhow::bail!("generated backend error"));
    let mut host = Fixture::configured(root, Some(factory)).await;
    let id = uuid::Uuid::new_v4().to_string();
    let device = host.pair(&id).await;
    for _ in 0..2 {
        assert!(connect(&device, &host.trust(&id))
            .await
            .is_err());
        assert!(host
            .handle
            .state
            .active
            .lock()
            .unwrap()
            .is_empty());
    }
    host.finish().await;
}

#[tokio::test]
async fn browser_origin_and_wss_route_are_checked_before_device_authentication() {
    use tokio_tungstenite::{client_async, tungstenite::{client::IntoClientRequest, Error}};
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("wss.yaml"), "allowed_origins: [https://controller.example.test]\n").unwrap();
    let host = Fixture::at(root.path().to_path_buf()).await;
    let found = inspect(&host.endpoint).await.unwrap();
    let cases = [("/v1/signal", "https://controller.example.test", true),
        ("/v1/signal", "https://foreign.example.test", false),
        ("/v1/signal?other=1", "https://controller.example.test", false)];
    for (path, origin, allowed) in cases {
        let tcp = TcpStream::connect(&host.endpoint).await.unwrap();
        let tls = tls::pinned(tcp, &found.certificate).await.unwrap();
        let mut request = format!("wss://{}{path}", host.endpoint).into_client_request().unwrap();
        request.headers_mut().insert("Origin", origin.parse().unwrap());
        match (client_async(request, tls).await, allowed) {
            (Ok((mut ws, _)), true) => {
                wire::send(&mut ws, &wire::First::Info {version: 1}).await.unwrap();
                assert!(matches!(wire::receive(&mut ws, 16 * 1024).await.unwrap(), wire::Welcome::Info {version: 1,..}));
            }
            (Err(Error::Http(response)), false) => assert_eq!(response.status(), 403),
            _ => panic!("unexpected WSS origin/path decision"),
        }
    }
    assert!(host.handle.clients().is_empty());
    host.finish().await;
}

#[test]
fn browser_mdns_candidates_keep_the_signaling_peer_without_dns_lookups() {
    let peer: IpAddr = "192.0.2.25".parse().unwrap();
    let sdp = "a=candidate:1 1 udp 42 fd21.local 50000 typ host\r\na=candidate:2 1 tcp 42 fd21.local 9 typ host\r\n";
    let actual = browser_candidates(sdp, peer).unwrap();
    assert_eq!(actual, "a=candidate:1 1 udp 42 192.0.2.25 50000 typ host\r\n");
}

#[test]
fn partial_or_invalid_configured_tls_cannot_fall_back_to_generated_identity() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::open(&dir.path().join("identity.json")).unwrap();
    let cert = dir.path().join("wss-chain.pem");
    let (original, public) = tls::acceptor(dir.path(), &identity).unwrap();
    drop(original);
    assert_eq!(public, identity.certificate);
    std::fs::write(&cert, b"bad input").unwrap();
    assert!(tls::acceptor(dir.path(), &identity).is_err());
    #[cfg(unix)] {
        std::fs::remove_file(&cert).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), cert).unwrap();
        assert!(tls::acceptor(dir.path(), &identity).is_err());
    }
}

#[tokio::test]
async fn browser_certificate_keeps_native_leaf_and_uses_strict_dns_or_ip_tls() {
    use rustls::pki_types::ServerName;
    use tokio_rustls::TlsConnector;

    let root = tempfile::tempdir().unwrap();
    let identity = Identity::open(&root.path().join("server-identity.json")).unwrap();
    let browser = rcgen::generate_simple_self_signed(vec![
        "screen.example.test".into(),
        "127.0.0.1".into(),
    ])
    .unwrap();
    std::fs::write(root.path().join("wss-browser-chain.pem"), browser.cert.pem()).unwrap();
    assert!(tls::acceptor(root.path(), &identity).is_err());
    crate::private_file::write_atomic(
        &root.path().join("wss-browser-key.pem"),
        browser.key_pair.serialize_pem().as_bytes(),
    )
    .unwrap();
    let host = Fixture::at(root.path().to_path_buf()).await;
    let found = inspect(&host.endpoint).await.unwrap();
    assert_eq!(found.certificate, identity.certificate);
    let mut roots = rustls::RootCertStore::empty();
    roots.add(browser.cert.der().clone()).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    for name in ["screen.example.test", "127.0.0.1"] {
        let socket = TcpStream::connect(&host.endpoint).await.unwrap();
        let stream = connector
            .connect(ServerName::try_from(name).unwrap(), socket)
            .await
            .unwrap();
        assert_eq!(
            stream.get_ref().1.peer_certificates().unwrap()[0],
            *browser.cert.der()
        );
    }
    let socket = TcpStream::connect(&host.endpoint).await.unwrap();
    assert!(connector
        .connect(ServerName::try_from("wrong.example.test").unwrap(), socket)
        .await
        .is_err());
    host.finish().await;
}

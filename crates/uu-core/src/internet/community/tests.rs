use super::*;
use crate::{
    device_auth::PairApproval,
    device_book::{Destination, Store},
    device_internet::{self, EndpointStatus},
    device_trust::{Permissions, TrustStore},
    internet::community::{Contact, Node},
    media::{self, MediaStats},
    native,
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::{path::PathBuf, sync::atomic::Ordering};

fn identity() -> (Ed25519KeyPair, Inbox) {
    let signing = Ed25519KeyPair::from_seed_unchecked(&random::<32>()).unwrap();
    let inbox = signing.public_key().as_ref().try_into().unwrap();
    (signing, inbox)
}

fn registration(signing: &Ed25519KeyPair, inbox: Inbox, cookie: Token) -> Datagram {
    let proof = signing.sign(&super::super::proof_message(REGISTER_DOMAIN, &cookie));
    Datagram::Register {
        inbox,
        cookie,
        proof: proof.as_ref().try_into().unwrap(),
    }
}

#[test]
fn leases_require_both_address_validation_and_possession_of_the_inbox_key() {
    let state = Arc::new(State::new(1, 128 * 1024));
    let endpoint = SocketAddr::from(([192, 0, 2, 1], 12345));
    let other = SocketAddr::from(([192, 0, 2, 1], 12346));
    let now = Instant::now();
    let (owned, inbox) = identity();
    let (spoof, another) = identity();
    let hello = Datagram::Renew {
        inbox,
        lease: [0; 16],
    };
    let Some(Datagram::Challenge(cookie)) = state.registration(endpoint, hello, now) else {
        panic!()
    };
    assert!(state.online.lock().unwrap().is_empty());
    assert!(state
        .registration(other, registration(&owned, inbox, cookie), now)
        .is_none());
    assert!(state
        .registration(endpoint, registration(&spoof, inbox, cookie), now)
        .is_none());
    let Some(Datagram::Registered(lease)) =
        state.registration(endpoint, registration(&owned, inbox, cookie), now)
    else {
        panic!()
    };
    let renew = Datagram::Renew { inbox, lease };
    assert_eq!(
        state.registration(endpoint, renew, now),
        Some(Datagram::Registered(lease))
    );
    assert!(matches!(
        state.registration(other, renew, now),
        Some(Datagram::Challenge(_))
    ));
    assert_eq!(state.online.lock().unwrap()[&inbox].endpoint, endpoint);
    let new_cookie = state.cookie(other, another, 0);
    assert!(state
        .registration(other, registration(&spoof, another, new_cookie), now)
        .is_none());
    assert!(state
        .registration(
            endpoint,
            registration(&owned, inbox, cookie),
            now + Duration::from_secs(31)
        )
        .is_none());
    assert!(matches!(
        state.registration(endpoint, renew, now + LEASE),
        Some(Datagram::Challenge(_))
    ));
}

#[test]
fn valid_datagrams_reject_truncation_and_trailing_bytes() {
    for request in [
        Datagram::Renew {
            inbox: random(),
            lease: random(),
        },
        Datagram::Register {
            inbox: random(),
            cookie: random(),
            proof: random(),
        },
        Datagram::Challenge(random()),
        Datagram::Registered(random()),
        Datagram::Ring {
            lease: random(),
            ticket: random(),
        },
    ] {
        for (mode, other) in [
            (DatagramMode::Legacy, DatagramMode::Mesh),
            (DatagramMode::Mesh, DatagramMode::Legacy),
        ] {
            let mut bytes = request.bytes(mode);
            assert_eq!(Datagram::parse(&bytes, mode), Some(request));
            assert_eq!(Datagram::parse(&bytes, other), None);
            assert_eq!(Datagram::parse(&bytes[..bytes.len() - 1], mode), None);
            bytes.push(0);
            assert_eq!(Datagram::parse(&bytes, mode), None);
        }
    }
}

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("eclipse-community-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Lab {
    node: Node,
    state: Arc<State>,
    stop: watch::Sender<bool>,
    server: tokio::task::JoinHandle<Result<()>>,
}

impl Lab {
    async fn start() -> Self {
        crate::install_crypto_provider();
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let tls = TlsAcceptor::from(Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![certificate.cert.der().clone()],
                    PrivateKeyDer::Pkcs8(certificate.key_pair.serialize_der().into()),
                )
                .unwrap(),
        ));
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let node = Node::new(
            &format!("wss://{}", tcp.local_addr().unwrap()),
            udp.local_addr().unwrap().port(),
            Some(certificate.cert.pem()),
        )
        .unwrap();
        let state = Arc::new(State::new(32, 128 * 1024));
        let serving = state.clone();
        let (stop, receiver) = watch::channel(false);
        let server = tokio::spawn(async move {
            tokio::try_join!(
                udp_loop(udp.clone(), serving.clone(), receiver.clone()),
                tcp_loop(tcp, udp, tls, serving, receiver)
            )?;
            Ok(())
        });
        Self {
            node,
            state,
            stop,
            server,
        }
    }

    async fn shutdown(self) {
        self.stop.send_replace(true);
        timeout(Duration::from_secs(3), self.server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn community_pairing_streams_without_a_held_tls_connection_and_reconnects_on_backup() {
    let root = Temp::new();
    let primary = Lab::start().await;
    let backup = Lab::start().await;
    let nodes = vec![primary.node.clone(), backup.node.clone()];
    let (access, mut requests) = crate::device_network_tests::access(&root.0);
    let code = access.begin_community_pairing(&nodes).unwrap();
    let contact = Contact::parse(&code).unwrap();
    let mut changed = contact.clone();
    changed.inbox = hex::encode(random::<32>());
    assert!(
        changed.encode().is_err(),
        "changing the inbox must invalidate the host signature"
    );

    let cfg = |label: &str| crate::Config {
        data_dir: root.0.join(label),
        state_dir: root.0.join(format!("{label}-state")),
        signaling_host: "unused.invalid".into(),
    };
    let view_config = cfg("viewer");
    let viewer_store = Store::open(view_config.at("device-trust")).unwrap();
    let host_id = contact.device.id();
    let host_name = contact.device.name.clone();
    let profile = viewer_store
        .upsert_device(
            &host_name,
            Destination::Community { contact },
            Some(&host_id),
        )
        .unwrap();
    let mut sharing = crate::device_book::Sharing::default().native();
    sharing.source = native::CaptureSource::Synthetic {
        width: 320,
        height: 180,
        fps: 30,
    };
    sharing.fps = 30;
    sharing.rate_control = Default::default();
    sharing.encoder = native::EncoderPreference::Software;
    sharing.video_policy = Some(crate::native_quality::Policy {
        codecs: vec![native::VideoCodec::H264],
        preferred_codec: None,
    });
    sharing.audio = None;
    sharing.allow_input = false;
    let (host_stop, host_rx) = watch::channel(false);
    let (endpoint, mut state) = watch::channel(EndpointStatus::Starting);
    let (progress, _) = watch::channel(native::HostStatus::Starting);
    let host = tokio::spawn(device_internet::listen_community(
        nodes,
        cfg("host"),
        sharing,
        access.clone(),
        host_rx,
        endpoint,
        progress,
        None,
    ));
    timeout(
        Duration::from_secs(5),
        state.wait_for(|state| matches!(state, EndpointStatus::Ready)),
    )
    .await
    .unwrap()
    .unwrap();
    timeout(Duration::from_secs(5), async {
        while backup.state.online.lock().unwrap().is_empty()
            || primary.state.online.lock().unwrap().is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(primary.state.sources.lock().unwrap().is_empty());
    assert!(backup.state.sources.lock().unwrap().is_empty());

    let mut primary = Some(primary);
    for index in 0..2 {
        let (send, mut receive) = media::frame_channel();
        let stats = Arc::new(MediaStats::default());
        let _ = stats.decoder_preference.set(media::DecoderKind::Software);
        let (stop, rx) = watch::channel(false);
        let launch = viewer_store.launch(&profile).unwrap();
        let running = tokio::spawn(crate::device_profile::view(
            launch,
            view_config.clone(),
            send,
            stats.clone(),
            rx,
            None,
        ));
        if index == 0 {
            let request = timeout(Duration::from_secs(12), requests.recv())
                .await
                .unwrap()
                .unwrap();
            request
                .respond
                .send(Some(
                    PairApproval::new(&stats.pairing.code().unwrap(), Permissions::VIEW).unwrap(),
                ))
                .ok();
        }
        let counts = &stats;
        let wait_frames = |count| async move {
            timeout(Duration::from_secs(12), async {
                while counts.decoded_total.load(Ordering::Acquire) < count {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
        };
        if wait_frames(12).await.is_err() {
            if running.is_finished() {
                panic!("viewer ended before media: {:?}", running.await);
            }
            panic!("timed out waiting for media on attempt {index}");
        }
        while receive.try_recv().is_ok() {}
        assert!(!running.is_finished());
        assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
        assert!(
            requests.try_recv().is_err(),
            "the saved public-key grant must avoid a second PIN"
        );
        let used = primary.as_ref().unwrap_or(&backup);
        assert!(
            used.state.sources.lock().unwrap().is_empty(),
            "temporary TLS sockets must retire after SDP exchange"
        );
        assert!(used.state.calls.lock().unwrap().is_empty());
        if let Some(primary) = primary.take() {
            primary.shutdown().await;
            let before = stats.decoded_total.load(Ordering::Acquire);
            wait_frames(before + 12)
                .await
                .expect("media continued after node shutdown");
            assert!(
                !running.is_finished(),
                "losing rendezvous must not interrupt direct media"
            );
        }
        stop.send_replace(true);
        timeout(Duration::from_secs(6), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    let route_id = viewer_store.launch(&profile).unwrap().route.id;
    let updated = Contact::create(
        &access.store,
        &host_name,
        std::slice::from_ref(&backup.node),
    )
    .unwrap();
    assert_eq!(
        viewer_store
            .upsert_device(
                &host_name,
                Destination::Community { contact: updated },
                Some(&host_id)
            )
            .unwrap(),
        profile
    );
    let launch = viewer_store.launch(&profile).unwrap();
    assert_eq!(launch.route.id, route_id);
    assert_eq!(launch.expected_peer.as_deref(), Some(host_id.as_str()));
    assert!(
        matches!(launch.route.destination, Destination::Community { contact }
        if contact.nodes == [backup.node.clone()])
    );

    let viewer = TrustStore::open(view_config.at("device-trust")).unwrap();
    access
        .revoke(&viewer.card("Generated viewer").id())
        .unwrap();
    access.pairing.close();
    let stats = Arc::new(MediaStats::default());
    let (send, _frames) = media::frame_channel();
    let (_stop, rx) = watch::channel(false);
    let denied = timeout(
        Duration::from_secs(15),
        crate::device_profile::view(
            viewer_store.launch(&profile).unwrap(),
            view_config,
            send,
            stats.clone(),
            rx,
            None,
        ),
    )
    .await
    .unwrap();
    assert!(
        denied.is_err(),
        "the community address must not bypass local revocation"
    );
    assert_eq!(stats.decoded_total.load(Ordering::Acquire), 0);
    host_stop.send_replace(true);
    timeout(Duration::from_secs(7), host)
        .await
        .unwrap()
        .unwrap();
    backup.shutdown().await;
}

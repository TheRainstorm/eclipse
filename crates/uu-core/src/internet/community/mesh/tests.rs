use super::*;
use crate::{
    device_auth::PairApproval,
    device_book::{Destination, Store},
    device_internet::{self, EndpointStatus},
    device_trust::Permissions,
    internet::community::Contact,
    media::{self, MediaStats},
    native,
    shared_host::Access,
};
use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{timeout, Instant},
};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("eclipse-community-mesh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn config(&self, name: &str) -> crate::Config {
        crate::Config {
            data_dir: self.0.join(name),
            state_dir: self.0.join(format!("{name}-state")),
            signaling_host: "unused.invalid".into(),
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Lab {
    dir: PathBuf,
    point: Point,
}

impl Lab {
    fn new(dir: PathBuf, bind: &str) -> Self {
        let socket = std::net::UdpSocket::bind(bind).unwrap();
        let point = Point::parse(&code(&dir, socket.local_addr().unwrap()).unwrap()).unwrap();
        Self { dir, point }
    }

    async fn start(&self, seeds: Vec<Point>) -> (watch::Sender<bool>, JoinHandle<Result<()>>) {
        let (stop, receive) = watch::channel(false);
        let running = tokio::spawn(serve(
            Config {
                bind: None,
                advertise: self.point.address,
                identity_dir: self.dir.clone(),
                seeds,
                max_online: 32,
                signal_kib_per_sec: 128,
            },
            receive,
        ));
        timeout(Duration::from_secs(4), async {
            loop {
                if discovery::find_at(&self.point, None, rand::random(), None).await.is_ok() {
                    break;
                }
                assert!(!running.is_finished(), "node failed to start");
            }
        })
        .await
        .expect("node did not accept QUIC on its UDP port");
        (stop, running)
    }
}

#[tokio::test]
async fn automatic_bind_uses_local_advertised_ip_and_does_not_hide_a_port_conflict() {
    let socket = node::bind_socket(None, "127.0.0.1:0".parse().unwrap()).unwrap();
    let local = socket.local_addr().unwrap();
    assert_eq!(local.ip(), std::net::Ipv4Addr::LOCALHOST);
    assert!(node::bind_socket(None, local).is_err());
    let different = node::bind_socket(Some("127.0.0.1:0".parse().unwrap()), local).unwrap();
    assert_ne!(local.port(), different.local_addr().unwrap().port());
}

#[test]
fn signed_device_identity_and_node_hint_have_separate_authority() {
    let root = Temp::new();
    let (access, _) = crate::device_network_tests::access(&root.0);
    let first = Lab::new(root.0.join("first"), "127.0.0.1:0");
    let second = Lab::new(root.0.join("second"), "127.0.0.1:0");
    let original = Identity::open(&first.dir).unwrap();
    assert_eq!(
        Identity::open(&first.dir)
            .unwrap()
            .point(first.point.address)
            .unwrap(),
        first.point
    );
    let mut record = original.record(first.point.clone()).unwrap();
    assert!(record.verify(unix_now().unwrap()).is_ok());
    record.point.address = second.point.address;
    assert!(record.verify(unix_now().unwrap()).is_err());
    assert!(!same_or_public(
        "192.0.2.2:3480".parse().unwrap(),
        "192.168.1.5:3480".parse().unwrap()
    ));

    let mut contact = Contact::create_mesh(&access.store, &access.name, &[first.point]).unwrap();
    let first_device = contact.device.id();
    contact.mesh = vec![second.point];
    assert_eq!(
        Contact::parse(&contact.encode().unwrap())
            .unwrap()
            .device
            .id(),
        first_device
    );
    contact.inbox = hex::encode([1; 32]);
    assert!(
        contact.validate().is_err(),
        "a node hint cannot replace the private inbox"
    );
}

async fn start_host(
    root: &Temp,
    access: Arc<Access>,
    point: Point,
) -> (watch::Sender<bool>, JoinHandle<()>) {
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
    let host = tokio::spawn(device_internet::listen_community_mesh(
        vec![point],
        root.config("host"),
        sharing,
        access,
        host_rx,
        endpoint,
        progress,
        None,
    ));
    timeout(
        Duration::from_secs(10),
        state.wait_for(|state| matches!(state, EndpointStatus::Ready)),
    )
    .await
    .expect("host failed to register over UDP")
    .unwrap();
    (host_stop, host)
}

async fn frames(stats: &MediaStats, count: u64, task: &mut JoinHandle<Result<()>>) {
    let samples = timeout(Duration::from_secs(10), async {
        while stats.decoded_total.load(Ordering::Acquire) < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    tokio::select! {
        result = task => panic!("viewer stopped before decoding {count} frames: {result:?}"),
        result = samples => result.unwrap_or_else(|_| panic!("decoded {} of {count} expected frames", stats.decoded_total.load(Ordering::Acquire))),
    }
    assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_device_code_streams_again_through_only_a_learned_node() {
    let root = Temp::new();
    let (access, mut requests) = crate::device_network_tests::access(&root.0);
    let first = Lab::new(root.0.join("first"), "127.0.0.1:0");
    let second = Lab::new(root.0.join("second"), "127.0.0.1:0");
    let initial =
        Contact::create_mesh(&access.store, &access.name, &[first.point.clone()]).unwrap();
    // Use a stable priority so the first call definitely reaches the seed.
    let target = routing::rendezvous_target(
        &unhex(&initial.inbox).unwrap(),
        &unhex(&initial.encryption_key).unwrap(),
    );
    let rank = |node: &Lab| routing::distance(&target, &routing::node_key(&node.point));
    let (seed, successor) = if rank(&first) <= rank(&second) {
        (first, second)
    } else {
        (second, first)
    };
    let (stop_seed, seed_task) = seed.start(vec![]).await;
    let (stop_successor, successor_task) = successor.start(vec![seed.point.clone()]).await;
    timeout(Duration::from_secs(12), async {
        loop {
            if discovery::find_at(&seed.point, None, rand::random(), None)
                .await
                .is_ok_and(|reply| {
                    reply
                        .neighbors
                        .iter()
                        .any(|hint| hint.point == successor.point)
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
    })
    .await
    .expect("seed did not independently verify the other node's advertised UDP address");
    let _ = probe(&successor.point)
        .await
        .expect("STUN must answer on the QUIC port");
    let mut spoofed = successor.point.clone();
    spoofed.certificate = hex::encode([42; 32]);
    assert!(discovery::find_at(&spoofed, None, rand::random(), None).await.is_err());

    let initial_code = access.begin_mesh_pairing(&[seed.point.clone()]).unwrap();
    let contact = Contact::parse(&initial_code).unwrap();
    assert_eq!(contact.mesh, [seed.point.clone()]);
    let viewer = root.config("viewer");
    let viewer_dir = viewer.at("device-trust");
    let book = Store::open(viewer_dir.clone()).unwrap();
    // Loopback is a deliberately configured local bootstrap in this fixture;
    // mutable contact hints are never authority to dial an internal address.
    let bootstrap = crate::internet::community::bootstrap::to_yaml(&[seed.point.clone()]).unwrap();
    viewer
        .write_data(crate::internet::community::bootstrap::FILE, &bootstrap)
        .unwrap();
    let host_id = contact.device.id();
    let profile = book
        .upsert_device(
            &access.name,
            Destination::Community { contact },
            Some(&host_id),
        )
        .unwrap();

    let (host_stop, host) = start_host(&root, access.clone(), seed.point.clone()).await;
    let start_viewer = || {
        let (tx, frames) = media::frame_channel();
        let stats = Arc::new(MediaStats::default());
        let _ = stats.decoder_preference.set(media::DecoderKind::Software);
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(crate::device_profile::view(
            book.launch(&profile).unwrap(),
            viewer.clone(),
            tx,
            stats.clone(),
            rx,
            None,
        ));
        (stop, task, stats, frames)
    };
    let (viewer_stop, mut task, stats, _frames) = start_viewer();
    let request = timeout(Duration::from_secs(8), requests.recv())
        .await
        .expect("first call did not reach pairing")
        .unwrap();
    let approval = PairApproval::new(&stats.pairing.code().unwrap(), Permissions::VIEW).unwrap();
    assert!(request.respond.send(Some(approval)).is_ok());
    frames(&stats, 12, &mut task).await;
    assert!(remembered(&viewer_dir).contains(&successor.point));
    assert!(remembered(access.store.directory()).contains(&successor.point));

    stop_seed.send_replace(true);
    timeout(Duration::from_secs(4), seed_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(discovery::find_at(&seed.point, None, rand::random(), None).await.is_err());
    frames(
        &stats,
        stats.decoded_total.load(Ordering::Acquire) + 12,
        &mut task,
    )
    .await;
    viewer_stop.send_replace(true);
    timeout(Duration::from_secs(6), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    host_stop.send_replace(true);
    timeout(Duration::from_secs(6), host)
        .await
        .unwrap()
        .unwrap();

    let before = Instant::now();
    let (host_stop, host) = start_host(&root, access.clone(), seed.point.clone()).await;
    let launch = book.launch(&profile).unwrap();
    assert_eq!(launch.expected_peer.as_deref(), Some(host_id.as_str()));
    let Destination::Community { contact } = launch.route.destination else {
        panic!("changed route");
    };
    assert_eq!(contact.encode().unwrap(), initial_code);
    let (viewer_stop, mut task, stats, _frames) = start_viewer();
    frames(&stats, 12, &mut task).await;
    assert!(
        requests.try_recv().is_err(),
        "a node change must not require a new pair approval"
    );
    let path = timeout(Duration::from_secs(4), async {
        loop {
            if let Some(path) = stats.connection.request().selected {
                break path;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("media path not reported");
    assert!(!path.relayed());
    assert_ne!(path.local.address, successor.point.address);
    assert_ne!(path.remote.address, successor.point.address);
    println!(
        "only discovered successor online: host re-registered and 12 frames decoded in {} ms",
        before.elapsed().as_millis()
    );
    viewer_stop.send_replace(true);
    timeout(Duration::from_secs(6), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    host_stop.send_replace(true);
    timeout(Duration::from_secs(6), host)
        .await
        .unwrap()
        .unwrap();
    stop_successor.send_replace(true);
    timeout(Duration::from_secs(4), successor_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

//! Real TLS pairing and generated-video regression. No system desktop/input.
use crate::{
    device_auth::{PairApproval, PairingControl, PairingDisplay},
    device_trust::{Permissions, TrustStore},
    native,
    native_lan::{self as lan, Config},
    shared_host::{Access, SessionGate},
};
use std::{
    sync::{
        atomic::Ordering,
        Arc,
    },
    time::Duration,
};
use tokio::sync::{mpsc, watch};

#[tokio::test]
async fn dual_stack_bind_failure_releases_the_other_family() {
    let root = std::env::temp_dir().join(format!("eclipse-dual-conflict-{}", uuid::Uuid::new_v4()));
    let (access, _) = access(&root);
    let occupied = crate::listen_socket::tcp((std::net::Ipv6Addr::UNSPECIFIED, 0).into()).unwrap();
    let port = occupied.local_addr().unwrap().port();
    let mut config = config(&root);
    config.bind = (std::net::Ipv4Addr::UNSPECIFIED, port).into();
    let (_, rx) = watch::channel(false);
    let (events, _) = mpsc::unbounded_channel();
    let error = lan::Server::bind_all_interfaces(config, rx, events, access, true, Default::default()).await.err().unwrap();
    assert!(format!("{error:#}").contains("IPv6"));
    let _released = crate::listen_socket::tcp((std::net::Ipv4Addr::UNSPECIFIED, port).into()).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dual_stack_host_authenticates_and_streams_both_families_on_one_service_port() {
    let root = std::env::temp_dir().join(format!("eclipse-dual-stack-{}", uuid::Uuid::new_v4()));
    let (access, _) = access(&root);
    let mut connected_notices = access.sessions.history.subscribe();
    let client = TrustStore::open(root.join("viewer")).unwrap();
    access.store.authorize(client.card("Generated viewer"), Permissions::VIEW).unwrap();
    client.authorize(access.store.card("Generated host"), Permissions::VIEW).unwrap();
    let expected = access.store.card("Generated host").id();
    let mut config = config(&root);
    config.bind = "0.0.0.0:0".parse().unwrap();
    let (stop, rx) = watch::channel(false);
    let (events, _) = mpsc::unbounded_channel();
    let ports = crate::stream_ports::UdpRange { first: 50500, last: 50519 };
    let (server, _) = lan::Server::bind_all_interfaces(config, rx, events, access.clone(), true, ports).await.unwrap();
    let port = server.address().unwrap().port();
    let serving = tokio::spawn(server.run());
    for ip in ["127.0.0.1", "::1"] {
        let address = std::net::SocketAddr::new(ip.parse().unwrap(), port);
        let endpoint = crate::native_discovery::endpoint(&address.to_string()).unwrap();
        let connection = lan::connect_device_with_udp_range(&endpoint, &client, "Generated viewer", Some(&expected),
            None, true, &PairingDisplay::default(), ports).await.unwrap();
        let invitation = connection.media.unwrap();
        assert_eq!(invitation.address().ip(), address.ip(), "media must retain the signaling family");
        let stats = Arc::new(crate::media::MediaStats::default());
        let _ = stats.decoder_preference.set(crate::media::DecoderKind::Software);
        let (frames, mut received) = crate::media::frame_channel();
        let (viewer_stop, viewer_rx) = watch::channel(false);
        let observed = stats.clone();
        let viewing = tokio::spawn(async move { invitation.view(frames,observed,viewer_rx,None).await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while stats.decoded_total.load(Ordering::Acquire) < 12 || stats.connection.snapshot().selected.is_none() {
                while received.try_recv().is_ok() {}
                assert!(!viewing.is_finished());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
        let path = stats.connection.snapshot().selected.unwrap();
        for port in [path.local.address.port(), path.remote.address.port()] {
            assert!((ports.first..=ports.last).contains(&port));
        }
        let notice = connected_notices.try_recv().expect("actual media connection must be announced");
        assert_eq!(notice.name, "Generated viewer");
        assert_eq!(notice.source, crate::connection_history::Source::Ip);
        assert!(notice.address.unwrap().is_loopback());
        assert_eq!(notice.address.unwrap().is_ipv6(), address.is_ipv6());
        viewer_stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), viewing).await.unwrap().unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            while !access.sessions.sessions().is_empty() { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.unwrap();
        let history = access.sessions.history.snapshot();
        let record = &history.records[0];
        assert_eq!(record.id, notice.id);
        assert_eq!(record.outcome, crate::connection_history::Outcome::Disconnected);
        assert!(record.connected_at.is_some() && record.ended_at.is_some());
    }
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), serving).await.unwrap().unwrap().unwrap();
    // Both listeners are retired, including when one family had no last client.
    let _v4 = crate::listen_socket::tcp((std::net::Ipv4Addr::UNSPECIFIED, port).into()).unwrap();
    let _v6 = crate::listen_socket::tcp((std::net::Ipv6Addr::UNSPECIFIED, port).into()).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
async fn password_public_key_and_temporary_code_authenticate_real_tls_and_generated_media() {
    use crate::device_auth::{PairingChoice,PairingMethod};
    let root=std::env::temp_dir().join(format!("eclipse-new-pairing-wire-{}",uuid::Uuid::new_v4()));
    let (access,mut requests)=access(&root);
    access.store.set_pairing_password("generated media fixture password",Permissions::VIEW).unwrap();
    let (stop,rx)=watch::channel(false);let (events,_)=mpsc::unbounded_channel();
    let (server,_)=lan::Server::bind_with_access(config(&root),rx,events,access.clone()).await.unwrap();
    let endpoint=server.address().unwrap().to_string();let serving=tokio::spawn(server.run());
    let expected=access.store.card("Generated host").id();
    for (index,method) in [PairingMethod::PublicKey,PairingMethod::Password,PairingMethod::TemporaryCode].into_iter().enumerate() {
        let client=TrustStore::open(root.join(format!("viewer-{index}"))).unwrap();
        let card=client.card("Generated viewer");
        if method==PairingMethod::PublicKey {access.store.authorize(card.clone(),Permissions::VIEW).unwrap();}
        let display=PairingDisplay::default();display.enable_choices();
        let choose=async {
            tokio::time::timeout(Duration::from_secs(4),async {
                while display.prompt().is_none(){tokio::time::sleep(Duration::from_millis(5)).await;}
            }).await.unwrap();
            display.choose(PairingChoice{method,password:zeroize::Zeroizing::new("generated media fixture password".into())}).unwrap();
            if method==PairingMethod::TemporaryCode {
                let request=requests.recv().await.unwrap();
                assert_eq!(request.method,method);
                request.respond.send(Some(PairApproval::new(&display.code().unwrap(),Permissions::VIEW).unwrap())).ok().unwrap();
            }
        };
        let (connected,_)=tokio::join!(lan::connect_device(&endpoint,&client,"Generated viewer",Some(&expected),None,true,&display),choose);
        let invitation=connected.unwrap().media.unwrap();
        let stats=Arc::new(crate::media::MediaStats::default());
        let _=stats.decoder_preference.set(crate::media::DecoderKind::Software);
        let (frames,mut received)=crate::media::frame_channel();let (viewer_stop,viewer_rx)=watch::channel(false);
        let observed=stats.clone();let viewing=tokio::spawn(async move{invitation.view(frames,observed,viewer_rx,None).await});
        tokio::time::timeout(Duration::from_secs(10),async {
            while stats.decoded_total.load(Ordering::Acquire)<12 {
                while received.try_recv().is_ok(){}
                assert!(!viewing.is_finished());tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert_eq!(stats.errors.load(Ordering::Relaxed),0);
        assert!(access.peer_permissions(&card.id()).unwrap().is_some());
        viewer_stop.send_replace(true);tokio::time::timeout(Duration::from_secs(5),viewing).await.unwrap().unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(6),async {
            while !access.sessions.sessions().is_empty(){tokio::time::sleep(Duration::from_millis(10)).await;}
        }).await.unwrap();
        access.pairing.close();
        let next=lan::connect_device(&endpoint,&client,"Generated viewer",Some(&expected),None,false,&PairingDisplay::default()).await;
        if method==PairingMethod::TemporaryCode {
            assert!(next.is_err());assert!(access.store.peer(&card.id()).unwrap().is_none());
            assert!(access.peer_permissions(&card.id()).unwrap().is_none());
        }else{assert!(next.is_ok());access.pairing.open();}
    }
    stop.send_replace(true);tokio::time::timeout(Duration::from_secs(5),serving).await.unwrap().unwrap().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

fn config(root: &std::path::Path) -> Config {
    Config {encoder_tuning:Default::default(),video_policy:None,codec:Default::default(),rate_control:Default::default(),
        name: "Generated host".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        discovery_bind: None,
        data_dir: root.join("lan"),
        source: native::CaptureSource::Synthetic {
            width: 320,
            height: 180,
            fps: 30,
        },
        fps: 30,
        bitrate_kbps: 400,
        encoder: native::EncoderPreference::Software,
        allow_input: false,
        audio: None,
        clipboard: None,
    }
}
pub(crate) fn access(
    root: &std::path::Path,
) -> (
    Arc<Access>,
    mpsc::UnboundedReceiver<crate::device_auth::PairRequest>,
) {
    let (send, receive) = mpsc::unbounded_channel();
    (
        Arc::new(Access {
            store: TrustStore::open(root.join("host-identity")).unwrap(),
            name: "Generated host".into(),
            pairing: Arc::new(PairingControl::new(send)),
            sessions: Arc::new(SessionGate::default()),
        }),
        receive,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unified_device_wss_listener_republishes_and_reconnects_with_the_same_grant_after_stream_close(
) {
    use crate::{
        device_internet::EndpointStatus,
        internet::{self, Provider, Settings},
        stream_ports::{UdpPorts, UdpRange},
    };
    let root = std::env::temp_dir().join(format!("eclipse-device-wss-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let lab = internet::test_support::AccountLab::start(&root, None).await.unwrap();
    let host_endpoint = lab.enroll("Generated host").unwrap();
    let viewer_endpoint = lab.enroll("Generated viewer").unwrap();
    let host_id = internet::account_client::device_id(&host_endpoint.url).unwrap();
    let settings = Settings {
        provider: Provider::SelfHosted,
        device_auth: true,
        server: host_endpoint.url,
        server_ca: host_endpoint.ca_file,
        server_token: host_endpoint.token_file,
        device: host_id,
        ..Default::default()
    };
    let viewer_settings = Settings {
        server: viewer_endpoint.url,
        server_token: viewer_endpoint.token_file,
        server_ca: viewer_endpoint.ca_file,
        ..settings.clone()
    };
    let cfg = |part: &str| crate::Config {
        data_dir: root.join(part),
        state_dir: root.join(format!("{part}-state")),
        signaling_host: "unused.invalid".into(),
    };
    let ports = UdpPorts {
        account: Some(UdpRange::ACCOUNT_TRIAL),
        ..Default::default()
    };
    for part in ["host", "viewer"] {
        crate::device_book::Store::open(cfg(part).at("device-trust"))
            .unwrap()
            .edit(|book| {
                book.sharing.stream_udp_ports = ports;
                Ok(())
            })
            .unwrap();
    }
    let (access, mut requests) = access(&root);
    access.pairing.open();
    let (host_stop, host_rx) = watch::channel(false);
    let (status, mut endpoint) = watch::channel(EndpointStatus::Starting);
    let (progress, _) = watch::channel(native::HostStatus::Starting);
    let sharing = native::SharingConfig {encoder_tuning:Default::default(),session:None,video_policy:Some(crate::native_quality::Policy {codecs:vec![native::VideoCodec::H264,native::VideoCodec::Av1],preferred_codec:None}),codec:Default::default(),rate_control:Default::default(),
        source: native::CaptureSource::Synthetic {
            width: 320,
            height: 180,
            fps: 30,
        },
        fps: 30,
        bitrate_kbps: 500,
        encoder: native::EncoderPreference::Software,
        session_limit: Some(Duration::from_secs(15)),
        allow_input: false,
        audio: Some(native::AudioSource::Synthetic),
        clipboard: None,
    };
    let (verification, verification_rx) = watch::channel(true);
    let (reconnect, reconnect_rx) = watch::channel(0);
    let hosting = tokio::spawn(crate::device_internet::listen_with_updates(
        settings.clone(),
        cfg("host"),
        sharing,
        access.clone(),
        host_rx,
        status,
        progress,
        None,
        crate::device_internet::EntranceUpdates { account: None, verification: Some(verification_rx), reconnect: Some(reconnect_rx) },
    ));
    for attempt in 0..2 {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if matches!(*endpoint.borrow_and_update(), EndpointStatus::Ready) {
                    break;
                }
                endpoint.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        if attempt == 1 {
            // Fallback never bypasses the host allowlist, even when the
            // receiver advertises a decoder for the requested format.
            let rejected = Arc::new(crate::media::MediaStats::default());
            rejected.native_codec_capabilities.set(vec![native::VideoCodec::H264,native::VideoCodec::Hevc]).unwrap();
            rejected.native_quality_request.set(crate::native_quality::Request {
                fps:30,bounds:None,bitrate_kbps:Some(500),codec:Some(native::VideoCodec::Hevc),
            }).unwrap();
            rejected.audio.output_enabled.store(false,Ordering::Release);
            let (frames,_received)=crate::media::frame_channel();
            let (_stop,rx)=watch::channel(false);
            let result=tokio::time::timeout(Duration::from_secs(8),internet::view(viewer_settings.clone(),cfg("viewer"),frames,rejected.clone(),rx,None)).await.unwrap();
            assert!(result.is_err(),"a disabled host format must fail explicitly");
            assert_eq!(rejected.decoded_total.load(Ordering::Acquire),0);
            tokio::time::timeout(Duration::from_secs(3),async {
                while !access.sessions.sessions().is_empty() {tokio::time::sleep(Duration::from_millis(10)).await;}
            }).await.expect("failed preparation must release its session before reconnect");
        }
        let stats = Arc::new(crate::media::MediaStats::default());
        stats.audio.output_enabled.store(false, Ordering::Release);
        let (frames, mut received) = crate::media::frame_channel();
        let (viewer_stop, viewer_rx) = watch::channel(false);
        let observed = stats.clone();
        let first_viewer_settings = viewer_settings.clone();
        let config = cfg("viewer");
        let viewing = tokio::spawn(async move {
            internet::view(first_viewer_settings, config, frames, observed, viewer_rx, None).await
        });
        if attempt == 0 {
            let request = tokio::time::timeout(Duration::from_secs(8), requests.recv())
                .await
                .unwrap()
                .unwrap();
            let pin = stats.pairing.code().unwrap();
            assert_eq!(pin.len(), 4, "a current controller sees the advertised four-digit capability");
            request
                .respond
                .send(Some(
                    PairApproval::new(&pin, Permissions::VIEW).unwrap(),
                ))
                .ok();
        }
        tokio::time::timeout(Duration::from_secs(12), async {
            while stats.decoded_total.load(Ordering::Relaxed) < 12
                || stats.audio.packets.load(Ordering::Relaxed) == 0
            {
                while received.try_recv().is_ok() {}
                assert!(
                    !viewing.is_finished(),
                    "viewer ended before generated media"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
        assert!(stats.pairing.code().is_none());
        let second_stats=Arc::new(crate::media::MediaStats::default());second_stats.audio.output_enabled.store(false,Ordering::Release);
        let (second_frames,mut second_received)=crate::media::frame_channel();
        let (second_stop,second_rx)=watch::channel(false);
        let second_settings=viewer_settings.clone();let second_cfg=cfg("viewer");let second_observed=second_stats.clone();
        let second=tokio::spawn(async move{internet::view(second_settings,second_cfg,second_frames,second_observed,second_rx,None).await});
        tokio::time::timeout(Duration::from_secs(12),async {
            while second_stats.decoded_total.load(Ordering::Acquire)<12
                || second_stats.connection.snapshot().selected.is_none() {
                while received.try_recv().is_ok(){}while second_received.try_recv().is_ok(){}
                assert!(!viewing.is_finished() && !second.is_finished(),"second WSS viewer must not replace the first");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(access.sessions.sessions().len(),2);
        assert_eq!(second_stats.errors.load(Ordering::Acquire),0);
        let account_path = second_stats.connection.snapshot().selected.unwrap();
        assert!(!account_path.relayed());
        let range = ports.account_range();
        for port in [account_path.local.address.port(), account_path.remote.address.port()] {
            assert!((range.first..=range.last).contains(&port));
        }
        if attempt == 0 {
            // The account host becomes an IP viewer while both account streams
            // stay active. Only the separate fixed IP range is used for it.
            let (ip_access, _) = self::access(&root.join("ip-target"));
            let target = ip_access.store.card("IP target");
            let ip_client = TrustStore::open(cfg("host").at("device-trust")).unwrap();
            let viewer = ip_client.card("IP viewer");
            ip_access.store.authorize(viewer, Permissions::VIEW).unwrap();
            ip_client.authorize(target.clone(), Permissions::VIEW).unwrap();
            let (ip_stop, ip_rx) = watch::channel(false);
            let (ip_events, _receive) = mpsc::unbounded_channel();
            let (ip_host, _) = lan::Server::bind_with_access(
                self::config(&root.join("ip-target")), ip_rx, ip_events, ip_access,
            ).await.unwrap();
            let address = ip_host.address().unwrap().to_string();
            let serving_ip = tokio::spawn(ip_host.run());
            let connection = lan::connect_device_with_udp_range(
                &address, &ip_client, "IP viewer", Some(&target.id()), None, true,
                &PairingDisplay::default(), ports.ip,
            ).await.unwrap();
            let ip_stats = Arc::new(crate::media::MediaStats::default());
            let _ = ip_stats.decoder_preference.set(crate::media::DecoderKind::Software);
            let (ip_frames, mut ip_received) = crate::media::frame_channel();
            let (ip_viewer_stop, ip_viewer_rx) = watch::channel(false);
            let observed = ip_stats.clone();
            let media = connection.media.unwrap();
            let viewing_ip = tokio::spawn(async move {
                media.view(ip_frames, observed, ip_viewer_rx, None).await
            });
            tokio::time::timeout(Duration::from_secs(8), async {
                while ip_stats.decoded_total.load(Ordering::Acquire) < 12
                    || ip_stats.connection.snapshot().selected.is_none()
                {
                    assert!(!viewing.is_finished() && !second.is_finished() && !viewing_ip.is_finished());
                    while ip_received.try_recv().is_ok() {}
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();
            let path = ip_stats.connection.snapshot().selected.unwrap();
            assert!(!path.relayed());
            for port in [path.local.address.port(), path.remote.address.port()] {
                assert!((ports.ip.first..=ports.ip.last).contains(&port));
            }
            assert_eq!(ip_stats.errors.load(Ordering::Acquire), 0);
            ip_viewer_stop.send_replace(true);
            tokio::time::timeout(Duration::from_secs(5), viewing_ip).await.unwrap().unwrap().unwrap();
            ip_stop.send_replace(true);
            tokio::time::timeout(Duration::from_secs(5), serving_ip).await.unwrap().unwrap().unwrap();
        }
        second_stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5),second).await.unwrap().unwrap().unwrap();
        if attempt == 0 {
            // Turning verification back on drains this entrance, not the
            // already authenticated media session. The next attempt waits
            // for the replacement WSS connection to be verified.
            verification.send_replace(false);
        } else {
            reconnect.send_replace(1);
        }
        tokio::time::timeout(Duration::from_secs(3),
            endpoint.wait_for(|state| matches!(state, EndpointStatus::Starting)))
            .await.unwrap().unwrap();
        let before=stats.decoded_total.load(Ordering::Acquire);
        tokio::time::timeout(Duration::from_secs(6),async {
            while stats.decoded_total.load(Ordering::Acquire)<before+12 {
                while received.try_recv().is_ok(){}assert!(!viewing.is_finished(),"leaving one WSS session cannot disconnect another");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        viewer_stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), viewing)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(7), async {
            while access.sessions.active_peer().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        access.pairing.close();
        assert_eq!(access.store.peers().unwrap().len(), 1);
    }
    assert!(
        requests.try_recv().is_err(),
        "trusted reconnect must not ask for another code"
    );
    host_stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), hosting)
        .await
        .unwrap()
        .unwrap();
    lab.close().await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn temporary_verification_retries_only_the_selected_host_entrance() {
    use crate::{device_internet::EndpointStatus, internet::{self, Provider, Settings}};
    let root = tempfile::tempdir().unwrap();
    let lab = internet::test_support::AccountLab::start(root.path(), None).await.unwrap();
    let host = lab.enroll("Temporary TLS host").unwrap();
    let device = internet::account_client::device_id(&host.url).unwrap();
    let config = crate::Config {
        data_dir: root.path().join("host"), state_dir: root.path().join("state"),
        signaling_host: "fixture.invalid".into(),
    };
    let settings = Settings {
        provider: Provider::SelfHosted, device_auth: true,
        server: host.url, server_token: host.token_file, device,
        server_ca: None, // The loopback server uses an untrusted test certificate.
        ..Default::default()
    };
    let (access, _) = access(root.path());
    let (stop, receive) = watch::channel(false);
    let (status, mut state) = watch::channel(EndpointStatus::Starting);
    let (progress, _) = watch::channel(native::HostStatus::Starting);
    let (choice, choice_rx) = watch::channel(false);
    let task = tokio::spawn(crate::device_internet::listen_with_updates(
        settings, config, crate::device_book::Sharing::default().native(), access,
        receive, status, progress, None,
        crate::device_internet::EntranceUpdates { account: None, verification: Some(choice_rx), reconnect: None },
    ));
    tokio::time::timeout(Duration::from_secs(8),
        state.wait_for(|s| matches!(s, EndpointStatus::Error(_)))).await.unwrap().unwrap();
    choice.send_replace(true);
    tokio::time::timeout(Duration::from_secs(8),
        state.wait_for(|s| matches!(s, EndpointStatus::Ready))).await.unwrap().unwrap();
    choice.send_replace(false);
    tokio::time::timeout(Duration::from_secs(8),
        state.wait_for(|s| matches!(s, EndpointStatus::Error(_)))).await.unwrap().unwrap();
    choice.send_replace(true);
    tokio::time::timeout(Duration::from_secs(8),
        state.wait_for(|s| matches!(s, EndpointStatus::Ready))).await.unwrap().unwrap();
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
    lab.close().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unified_device_tls_concurrent_streams_survive_revoking_another_viewer() {
    let root = std::env::temp_dir().join(format!("eclipse-network-{}", uuid::Uuid::new_v4()));
    let (access, mut requests) = access(&root);
    access.pairing.open();
    let (stop, rx) = watch::channel(false);
    let (events, _) = mpsc::unbounded_channel();
    let (server, _) = lan::Server::bind_with_access(config(&root), rx, events, access.clone())
        .await
        .unwrap();
    let endpoint = server.address().unwrap().to_string();
    let serving = tokio::spawn(server.run());
    let a = TrustStore::open(root.join("a")).unwrap();
    let c = TrustStore::open(root.join("c")).unwrap();
    for (store, name, permission) in [
        (&a, "A", Permissions::CONTROL),
        (&c, "C", Permissions::VIEW),
    ] {
        let display = PairingDisplay::default();
        let approve = async {
            let request = requests.recv().await.unwrap();
            request
                .respond
                .send(Some(
                    PairApproval::new(&display.code().unwrap(), permission).unwrap(),
                ))
                .ok();
        };
        let (connected, _) = tokio::join!(
            lan::connect_device(&endpoint, store, name, None, None, false, &display),
            approve
        );
        let connected = connected.unwrap();
        assert!(connected.media.is_none());
        assert!(display.code().is_none());
        assert_eq!(
            connected.peer.id(),
            access.store.card("Generated host").id()
        );
    }
    assert_eq!(access.store.peers().unwrap().len(), 2);
    assert!(access.sessions.active_peer().is_none());
    access.pairing.close();
    let display = PairingDisplay::default();
    let expected = access.store.card("Generated host").id();
    let connected = lan::connect_device(&endpoint, &a, "A", Some(&expected), None, true, &display)
        .await
        .unwrap();
    assert!(display.code().is_none());
    let invite = connected.media.unwrap();
    let stats = Arc::new(crate::media::MediaStats::default());
    let (frames, mut receiver) = crate::media::frame_channel();
    let (viewer_stop, viewer_rx) = watch::channel(false);
    let observed = stats.clone();
    let viewing =
        tokio::spawn(async move { invite.view(frames,observed,viewer_rx,None).await });
    tokio::time::timeout(Duration::from_secs(12), async {
        while stats.decoded_total.load(Ordering::Relaxed) < 12 {
            while receiver.try_recv().is_ok() {}
            assert!(!viewing.is_finished());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let c_connected=lan::connect_device(&endpoint,&c,"C",Some(&expected),None,true,&PairingDisplay::default()).await.unwrap();
    let c_invite=c_connected.media.unwrap();
    let c_stats=Arc::new(crate::media::MediaStats::default());
    let (c_frames,mut c_received)=crate::media::frame_channel();
    let (c_stop,c_rx)=watch::channel(false);let c_observed=c_stats.clone();
    let c_viewing=tokio::spawn(async move{c_invite.view(c_frames,c_observed,c_rx,None).await});
    tokio::time::timeout(Duration::from_secs(12),async {
        while c_stats.decoded_total.load(Ordering::Acquire)<12 {
            while c_received.try_recv().is_ok(){}while receiver.try_recv().is_ok(){}
            assert!(!viewing.is_finished() && !c_viewing.is_finished());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert_eq!(access.sessions.sessions().len(),2);
    let c_before=c_stats.decoded_total.load(Ordering::Acquire);
    access.revoke(&a.card("A").id()).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), viewing)
        .await
        .unwrap();
    ended.unwrap().unwrap();
    assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
    assert!(access
        .store
        .peer(&c.card("C").id())
        .unwrap()
        .unwrap()
        .inbound
        .is_some());
    let denied =
        lan::connect_device(&endpoint, &a, "A", Some(&expected), None, false, &display).await;
    assert!(denied.is_err());
    tokio::time::timeout(Duration::from_secs(6),async {
        while c_stats.decoded_total.load(Ordering::Acquire)<c_before+12 {
            while c_received.try_recv().is_ok(){}
            assert!(!c_viewing.is_finished(),"revoking A cannot stop C");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert_eq!(c_stats.errors.load(Ordering::Acquire),0);
    c_stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5),c_viewing).await.unwrap().unwrap().unwrap();
    viewer_stop.send_replace(true);
    stop.send_replace(true);
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saved_certificate_and_legacy_bearer_do_not_grant_device_authority() {
    let root = std::env::temp_dir().join(format!("eclipse-old-grant-{}", uuid::Uuid::new_v4()));
    let (access, mut requests) = access(&root);
    let (stop, rx) = watch::channel(false);
    let (events, _) = mpsc::unbounded_channel();
    let (server, handle) = lan::Server::bind_with_access(config(&root), rx, events, access.clone())
        .await.unwrap();
    handle.close_pairing();
    let endpoint = server.address().unwrap().to_string();
    let serving = tokio::spawn(server.run());
    let found = lan::inspect(&endpoint).await.unwrap();
    let old = crate::native_lan_store::Device {
        id: found.info.id, name: found.info.name, endpoint: endpoint.clone(),
        certificate: found.certificate, peer_id: None, token: vec![0x4b; 32],
    };
    let client = TrustStore::open(root.join("client-identity")).unwrap();
    let display = PairingDisplay::default();
    let peer = client.card("Upgraded client").id();
    assert!(lan::connect(&old, client.directory()).await.is_err());
    assert!(lan::connect_device(&endpoint, &client, "Upgraded client", None,
        Some(&old), false, &display).await.is_err());
    assert!(access.store.peer(&peer).unwrap().is_none());
    access.pairing.open();
    let expected = access.store.card("Generated host").id();
    let approval = async {
        let request = requests.recv().await.unwrap();
        request
            .respond
            .send(Some(
                PairApproval::new(&display.code().unwrap(), Permissions::VIEW).unwrap(),
            ))
            .ok();
    };
    let (connected, _) = tokio::join!(
        lan::connect_device(
            &endpoint,
            &client,
            "Upgraded client",
            Some(&expected),
            None,
            false,
            &display
        ),
        approval
    );
    assert_eq!(connected.unwrap().peer.id(), expected);
    assert_eq!(
        access.store.peer(&peer).unwrap().unwrap().inbound,
        Some(Permissions::VIEW)
    );
    stop.send_replace(true);
    serving.await.unwrap().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unified_device_internet_bootstrap_reuses_native_video_audio_after_short_code_authorization(
) {
    use crate::internet::{Connection, Settings, Transport};
    use anyhow::{Context, Result};
    use serde_json::Value;
    struct Memory {
        tx: mpsc::Sender<Value>,
        rx: mpsc::Receiver<Value>,
    }
    #[async_trait::async_trait]
    impl Transport for Memory {
        async fn send(&mut self, v: Value) -> Result<()> {
            self.tx.send(v).await.map_err(Into::into)
        }
        async fn receive(&mut self) -> Result<Value> {
            self.rx.recv().await.context("closed")
        }
        async fn close(&mut self) {
            self.rx.close();
        }
    }
    let root = std::env::temp_dir().join(format!("eclipse-internet-auth-{}", uuid::Uuid::new_v4()));
    let (access, mut requests) = access(&root);
    access.pairing.open();
    let existing_leases: Vec<_> = (0..6)
        .map(|_| access.sessions.claim("existing-authenticated-peer").unwrap())
        .collect();
    let active_sessions = access.sessions.clone();
    let pending_authentication = Arc::new(tokio::sync::Semaphore::new(4));
    let pending_permit = pending_authentication.clone().try_acquire_owned().unwrap();
    let (tx, rx) = mpsc::channel(8);
    let (tx2, rx2) = mpsc::channel(8);
    let viewer = Connection {
        transport: Box::new(Memory { tx, rx: rx2 }),
        session: "generated".into(),
        ice: crate::direct_ice::InternetIce::default(),
    };
    let host = Connection {
        transport: Box::new(Memory { tx: tx2, rx }),
        session: "generated".into(),
        ice: crate::direct_ice::InternetIce::default(),
    };
    let stats = Arc::new(crate::media::MediaStats::default());
    stats.audio.output_enabled.store(false, Ordering::Release);
    let (frames, mut received) = crate::media::frame_channel();
    let (viewer_stop, viewer_rx) = watch::channel(false);
    let (host_stop, host_rx) = watch::channel(false);
    let config = crate::Config {
        data_dir: root.join("viewer"),
        state_dir: root.join("viewer-state"),
        signaling_host: "unused.invalid".into(),
    };
    let observed = stats.clone();
    let viewing = tokio::spawn(async move {
        let settings = Settings {
            device_auth: true,
            ..Default::default()
        };
        crate::device_internet::view(
            viewer, &settings, &config, frames, observed, viewer_rx, None,
        )
        .await
    });
    let hosting = tokio::spawn(async move {
        let sharing = native::SharingConfig {encoder_tuning:Default::default(),session:None,video_policy:None,codec:Default::default(),rate_control:Default::default(),
            source: native::CaptureSource::Synthetic {
                width: 320,
                height: 180,
                fps: 30,
            },
            fps: 30,
            bitrate_kbps: 500,
            encoder: native::EncoderPreference::Software,
            session_limit: Some(Duration::from_secs(15)),
            allow_input: false,
            audio: Some(native::AudioSource::Synthetic),
            clipboard: None,
        };
        crate::device_internet::serve_connection_with_permit(
            host, sharing, &access, host_rx, None, None, Some(pending_permit),
        ).await
    });
    let request = tokio::time::timeout(Duration::from_secs(8), requests.recv())
        .await
        .unwrap()
        .unwrap();
    request
        .respond
        .send(Some(
            PairApproval::new(&stats.pairing.code().unwrap(), Permissions::VIEW).unwrap(),
        ))
        .ok();
    let observation = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            while received.try_recv().is_ok() {}
            if stats.decoded_total.load(Ordering::Relaxed) >= 24
                && stats.audio.packets.load(Ordering::Relaxed) > 0
            {
                break;
            }
            if viewing.is_finished() || hosting.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(active_sessions.sessions().len(), 7);
    assert_eq!(pending_authentication.available_permits(), 4,
        "authenticated streaming cannot retain a provisional authentication permit");
    let pending: Vec<_> = (0..4)
        .map(|_| pending_authentication.clone().try_acquire_owned().unwrap())
        .collect();
    assert!(pending_authentication.clone().try_acquire_owned().is_err(),
        "pending device authentication remains bounded while media is active");
    drop(pending);
    viewer_stop.send_replace(true);
    host_stop.send_replace(true);
    let viewed = viewing.await.unwrap();
    let hosted = hosting.await.unwrap();
    observation.unwrap();
    viewed.unwrap();
    let report = hosted.unwrap();
    assert!(report.sent >= 24);
    assert!(stats.decoded_total.load(Ordering::Relaxed) >= 24);
    assert!(stats.audio.packets.load(Ordering::Relaxed) > 0);
    assert_eq!(stats.errors.load(Ordering::Relaxed), 0);
    assert!(stats.pairing.code().is_none());
    assert_eq!(active_sessions.sessions().len(), 6);
    drop(existing_leases);
    assert!(active_sessions.sessions().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

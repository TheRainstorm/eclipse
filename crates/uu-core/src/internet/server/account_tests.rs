//! Exercise the actual TLS upgrade, authenticated socket and room lifecycle.
use super::account::{enrollment_proof_message, ControlEvent, ControlRequest};
use super::{serve_accounts, Event, ListenerConfig, Request};
use crate::{
    device_trust::TrustStore,
    internet::{
        accounts::{Action, Permissions, Role, Store},
        self_hosted::connect,
    },
};
use futures_util::{SinkExt, StreamExt};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const ADMIN: &str = "owner@example.test";
const MEMBER: &str = "member@example.test";
const PASS: &str = "test setup only 1739";
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
async fn send(socket: &mut Socket, value: &impl Serialize) {
    socket
        .send(Message::Text(serde_json::to_string(value).unwrap()))
        .await
        .unwrap();
}
async fn receive<T: DeserializeOwned>(socket: &mut Socket) -> T {
    timeout(Duration::from_secs(6), async {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(data) => socket.send(Message::Pong(data)).await.unwrap(),
                _ => panic!("unexpected WebSocket frame"),
            }
        }
    })
    .await
    .unwrap()
}
async fn control(
    base: &str,
    ca: &Path,
    token: Option<&str>,
    request: impl FnOnce(String) -> ControlRequest,
) -> ControlEvent {
    let mut ws = connect(&format!("{base}/v1/account"), Some(ca), token)
        .await
        .unwrap();
    let ControlEvent::Challenge { nonce } = receive(&mut ws).await else {
        panic!("challenge missing")
    };
    send(&mut ws, &request(nonce)).await;
    receive(&mut ws).await
}

struct Device {
    id: String,
    token: String,
    trust: TrustStore,
}
impl Device {
    async fn enroll(base: &str, ca: &Path, dir: &Path, email: &str) -> Self {
        let trust = TrustStore::open(dir).unwrap();
        let card = trust.card("Account fixture");
        let token = hex::encode(rand::random::<[u8; 32]>());
        let event = control(base, ca, None, |nonce| ControlRequest::Enroll {
            email: email.into(),
            password: PASS.into(),
            proof: trust.sign(&enrollment_proof_message(&nonce, email, &card, &token)),
            card: card.clone(),
            bearer: token.clone(),
        })
        .await;
        assert!(matches!(event,ControlEvent::Enrolled{token:issued} if issued==token));
        Device {
            id: card.id(),
            token,
            trust,
        }
    }
    async fn signal(&self, base: &str, ca: &Path, request: Request) -> Socket {
        let mut ws = connect(&format!("{base}/v1/signal"), Some(ca), None)
            .await
            .unwrap();
        let Event::BrowserChallenge { nonce, service } = receive(&mut ws).await else {
            panic!()
        };
        let card = self.trust.card("Fixture");
        send(
            &mut ws,
            &Request::Authenticate {
                version: 1,
                delegate: None,
                proof: self.trust.sign(&uu_proto::auth::signal_proof(
                    &nonce,
                    &service,
                    &card.id(),
                    &self.token,
                )),
                card,
                bearer: self.token.clone(),
            },
        )
        .await;
        assert!(matches!(receive(&mut ws).await,Event::Authenticated{device} if device==self.id));
        send(&mut ws, &request).await;
        ws
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn account_wss_enforces_device_scope_rotates_assistance_and_revokes_active_routes() {
    crate::install_crypto_provider();
    let temp = Temp(std::env::temp_dir().join(format!("account-wss-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(&temp.0).unwrap();
    let db = temp.0.join("accounts");
    let store = Store::new(db.clone());
    store.bootstrap(ADMIN, PASS).unwrap();
    store
        .manage(
            ADMIN,
            PASS,
            Action::CreateAccount {
                email: MEMBER.into(),
                password: PASS.into(),
                role: Role::Member,
                permissions: Permissions::default(),
            },
        )
        .unwrap();
    let pem = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let ca = temp.0.join("certificate");
    let key = temp.0.join("tls.key");
    std::fs::write(&ca, pem.cert.pem()).unwrap();
    std::fs::write(&key, pem.key_pair.serialize_pem()).unwrap();
    let bind = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let base = format!("wss://{bind}");
    let (stop, rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve_accounts(
        ListenerConfig {
            bind,
            certificate: ca.clone(),
            private_key: key,
            stun: vec![],
            trusted_web_origins: vec!["https://viewer.example.test".into()],
            admin_web_bind: None,
        },
        db,
        Some(crate::internet::relay::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            public_ip: std::net::Ipv4Addr::LOCALHOST.into(),
            min_port: 25000,
            max_port: 25010,
        }),
        rx,
    ));
    timeout(Duration::from_secs(3), async {
        while tokio::net::TcpStream::connect(bind).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await
        }
    })
    .await
    .unwrap();
    let host = Device::enroll(&base, &ca, &temp.0.join("host"), ADMIN).await;
    let viewer = Device::enroll(&base, &ca, &temp.0.join("viewer"), MEMBER).await;
    // A proof captured for another challenge cannot replace the device bearer.
    let owner = TrustStore::open(temp.0.join("host")).unwrap();
    let card = owner.card("Host");
    let replacement = hex::encode(rand::random::<[u8; 32]>());
    let replay = owner.sign(&enrollment_proof_message(
        &"0".repeat(64),
        ADMIN,
        &card,
        &replacement,
    ));
    assert!(matches!(
        control(&base, &ca, None, |_| ControlRequest::Enroll {
            email: ADMIN.into(), password: PASS.into(), card, proof: replay, bearer: replacement,
        }).await,
        ControlEvent::Error{code} if code == "invalid_enrollment_proof"
    ));
    let wrong_bound = format!("{base}/v1/signal?account={}", host.id);
    assert!(connect(&wrong_bound, Some(&ca), Some(&viewer.token))
        .await
        .is_err());
    let mut impostor = viewer
        .signal(
            &base,
            &ca,
            Request::Host {
                instance: uuid::Uuid::new_v4(),
                media_host: host.id.clone(),
                version: 5,
                device: host.id.clone(),
            },
        )
        .await;
    assert!(matches!(receive(&mut impostor).await, Event::Error { .. }));
    let mut hosting = host
        .signal(
            &base,
            &ca,
            Request::Host {
                instance: uuid::Uuid::new_v4(),
                media_host: host.id.clone(),
                version: 5,
                device: host.id.clone(),
            },
        )
        .await;
    assert!(matches!(receive(&mut hosting).await, Event::Ready));
    let mut hidden = viewer
        .signal(&base, &ca, Request::Directory { version: 1 })
        .await;
    assert!(matches!(receive(&mut hidden).await,Event::Directory{devices} if devices.is_empty()));
    let mut denied = viewer
        .signal(
            &base,
            &ca,
            Request::Join {
                version: 2,
                device: host.id.clone(),
            },
        )
        .await;
    assert!(matches!(receive(&mut denied).await, Event::Error { .. }));
    let mut probe = viewer
        .signal(
            &base,
            &ca,
            Request::Probe {
                version: 1,
                devices: vec![host.id.clone()],
            },
        )
        .await;
    assert!(matches!(receive(&mut probe).await, Event::Presence{online} if online.is_empty()));
    let allowed = Device::enroll(&base, &ca, &temp.0.join("same-owner"), ADMIN).await;
    let mut friendly = allowed
        .signal(&base, &ca, Request::Directory { version: 1 })
        .await;
    assert!(
        matches!(receive(&mut friendly).await, Event::Directory{devices} if devices.iter().any(|d| d.device == host.id))
    );
    let mut ordinary = allowed
        .signal(
            &base,
            &ca,
            Request::Join {
                version: 2,
                device: host.id.clone(),
            },
        )
        .await;
    let Event::Session {
        session: ordinary_id,
        stun,
        turn,
    } = receive(&mut ordinary).await
    else {
        panic!("missing regular session")
    };
    assert_eq!(stun.len(), 1);
    assert_eq!(turn.len(), 1);
    let address = stun[0].strip_prefix("stun:").unwrap();
    assert_eq!(
        turn[0].urls[0]
            .strip_prefix("turn:")
            .unwrap()
            .split('?')
            .next()
            .unwrap(),
        address
    );
    assert_ne!(address, "127.0.0.1:0");
    let Event::Session {
        session: host_session,
        turn: host_turn,
        ..
    } = receive(&mut hosting).await
    else {
        panic!("host grant missing")
    };
    assert_eq!(host_session, ordinary_id);
    assert_ne!(turn[0].username, host_turn[0].username);
    let disabled = control(&base, &ca, None, |_| ControlRequest::Manage {
        email: ADMIN.into(),
        password: PASS.into(),
        action: Action::SetZone {
            email: ADMIN.into(),
            zone: "lan".into(),
            within: false,
        },
    })
    .await;
    assert!(matches!(disabled, ControlEvent::Managed { .. }));
    assert!(matches!(receive(&mut hosting).await, Event::Ended{session} if session==ordinary_id));
    let status = || async {
        let mut ws = host
            .signal(&base, &ca, Request::AssistanceStatus { issue: None })
            .await;
        receive::<Event>(&mut ws).await
    };
    let locator = crate::internet::assistance_code::short_id(&host.id).unwrap();
    let knock = |device| viewer.signal(&base, &ca, Request::AskAssistance { device });
    // Unknown and rate-suppressed destinations must be indistinguishable.
    let unused = if locator == "000000000" { "999999999" } else { "000000000" };
    for target in [unused, &locator, &locator, &locator] {
        assert!(matches!(receive(&mut knock(target.into()).await).await, Event::AssistanceRequested));
    }
    assert!(matches!(receive(&mut knock(locator.clone()).await).await, Event::Error { code } if code=="rate_limited"));
    let sender = crate::internet::assistance_code::short_id(&viewer.id).unwrap();
    assert!(matches!(receive(&mut hosting).await, Event::AssistanceNotice { requester } if requester == sender));
    let Event::AssistanceStatus { challenge: Some(original), busy: false, .. } = status().await
        else { panic!("missing assistance challenge") };
    let join = || viewer.signal(&base, &ca, Request::JoinAssist { device: locator.clone() });
    let (mut first, mut second) = tokio::join!(join(), join());
    let (a, b) = tokio::join!(receive::<Event>(&mut first), receive::<Event>(&mut second));
    let (granted, wrong, mut session_socket) = if matches!(a, Event::Session { .. }) {
        (a, b, first)
    } else {
        (b, a, second)
    };
    assert!(matches!(wrong, Event::Error { .. }));
    let Event::Session { session, .. } = granted else { panic!("missing provisional session") };
    assert!(matches!(receive(&mut hosting).await,Event::AssistSession{session:s,challenge,..} if session==s && original==challenge));
    assert!(matches!(status().await, Event::AssistanceStatus { challenge: None, busy: true, .. }));
    send(
        &mut session_socket,
        &Request::Leave {
            session: session.clone(),
        },
    )
    .await;
    assert!(matches!(receive(&mut hosting).await,Event::Ended{session:s} if s==session));
    assert!(matches!(status().await, Event::AssistanceStatus { challenge: Some(c), busy: false, .. } if c==original));
    let mut rotation = host.signal(&base, &ca, Request::AssistanceStatus {
        issue: Some(crate::internet::account_client::AssistanceLifetime::Once)
    }).await;
    let Event::AssistanceStatus { challenge: Some(next), .. } = receive(&mut rotation).await else { panic!("missing replacement") };
    assert_ne!(original,next);
    let mut viewer_socket = join().await;
    let Event::Session { session: new_session, .. } = receive(&mut viewer_socket).await else { panic!("missing reservation") };
    assert!(matches!(receive(&mut hosting).await,Event::AssistSession{session:s,challenge,..} if s==new_session && challenge==next));
    store
        .manage(
            ADMIN,
            PASS,
            Action::RevokeDevice {
                device: viewer.id.clone(),
            },
        )
        .unwrap();
    assert!(matches!(receive(&mut hosting).await,Event::Ended{session:s} if s==new_session));
    assert!(connect(
        &format!("{base}/v1/signal?account={}", viewer.id),
        Some(&ca),
        Some(&viewer.token)
    )
    .await
    .is_err());
    stop.send_replace(true);
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_account_endpoints_and_current_versions_are_accepted() {
    use crate::internet::{account_client, self_hosted, test_support::AccountLab};
    let root = tempfile::tempdir().unwrap();
    let lab = AccountLab::start(root.path(), None).await.unwrap();
    let host = lab.enroll("Host").unwrap();
    let viewer = lab.enroll("Viewer").unwrap();
    let id = account_client::device_id(&host.url).unwrap();
    let ca = host.ca_file.as_deref();
    let token = account_client::wire_token(&host).unwrap();
    let mut retired = url::Url::parse(&host.url).unwrap();
    retired.set_query(Some("group=00000000-0000-0000-0000-000000000001"));
    assert!(connect(retired.as_str(), ca, Some(&token)).await.is_err());
    retired.set_query(None);
    assert!(connect(retired.as_str(), ca, Some(&token)).await.is_err());

    let mut socket = self_hosted::authenticated(&host).await.unwrap();
    send(
        &mut socket,
        &Request::Host {
            version: 2,
            device: id.clone(),
            instance: uuid::Uuid::new_v4(),
            media_host: id.clone(),
        },
    )
    .await;
    assert!(
        matches!(receive::<Event>(&mut socket).await, Event::Error { code } if code == "unsupported_version")
    );
    let mut listener = self_hosted::Listener::online_named(&host, &id, "Account host")
        .await
        .unwrap();

    let mut retired_join = self_hosted::authenticated(&viewer).await.unwrap();
    send(
        &mut retired_join,
        &Request::Join {
            version: 1,
            device: id.clone(),
        },
    )
    .await;
    assert!(
        matches!(receive::<Event>(&mut retired_join).await, Event::Error { code } if code == "unsupported_version")
    );

    let mut routes = Vec::new();
    for marker in 0..6 {
        let mut peer = self_hosted::join(&viewer, &id).await.unwrap();
        let mut incoming = listener.accept().await.unwrap();
        assert_eq!(peer.session, incoming.session);
        incoming
            .transport
            .send(serde_json::json!({"route": marker}))
            .await
            .unwrap();
        assert_eq!(peer.transport.receive().await.unwrap()["route"], marker);
        routes.push((peer, incoming));
    }
    let (mut first_viewer, mut first_host) = routes.remove(0);
    first_viewer.transport.close().await;
    first_host.transport.close().await;
    for (marker, (peer, incoming)) in routes.iter_mut().enumerate() {
        peer.transport
            .send(serde_json::json!({"remaining": marker}))
            .await
            .unwrap();
        assert_eq!(
            incoming.transport.receive().await.unwrap()["remaining"],
            marker
        );
        peer.transport.close().await;
        incoming.transport.close().await;
    }
    listener.close().await;
    lab.close().await;
}

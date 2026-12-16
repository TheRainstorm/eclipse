//! Exercise the GUI-issued one-shot handoff through the normal native serving
//! path, including a host with a separate protected service identity.
use super::*;
use crate::{
    device_auth::PairingControl,
    device_internet::EndpointStatus,
    internet::{self, accounts, enrollment, server},
    native,
    shared_host::{Access, SessionGate},
};
use std::sync::{atomic::Ordering, Arc};
use tokio::sync::{mpsc, watch};

struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
impl Directory {
    fn config(&self, name: &str) -> Config {
        Config {
            data_dir: self.0.join(name),
            state_dir: self.0.join(format!("{name}-state")),
            signaling_host: "fixture.invalid".into(),
        }
    }
}

#[tokio::test]
async fn account_login_certificate_choice_validates_the_trust_chain() {
    let root = tempfile::tempdir().unwrap();
    let lab = internet::test_support::AccountLab::start(root.path(), None).await.unwrap();
    let endpoint = lab.enroll("Account certificate fixture").unwrap();
    assert!(open(&endpoint.url, None, None, true).await.is_err());
    let trusted = open(&endpoint.url, endpoint.ca_file.as_deref(), None, true).await;
    let skipped = open(&endpoint.url, None, None, false).await;
    lab.close().await;
    assert!(trusted.is_ok());
    assert!(skipped.is_ok());
}

#[tokio::test]
async fn timed_assistance_reconnects_with_the_consumed_private_handoff() {
    let root = tempfile::tempdir().unwrap();
    let lab = internet::test_support::AccountLab::start(root.path(), None).await.unwrap();
    let client = Directory(root.path().join("reconnect"));
    let launcher_config = client.config("viewer");
    let host = lab.enroll("timed host").unwrap();
    let viewer = lab.enroll("timed viewer").unwrap();
    let service = |ep: &self_hosted::Config| Service {
        id: Uuid::new_v4().to_string(), name: "fixture".into(), address: ep.url.clone(),
        insecure_skip_verify: false, token_file: ep.token_file.clone(), certificate: ep.ca_file.clone(),
        host_enabled: true, published_name: device_id(&ep.url).unwrap(),
    };
    let publisher = service(&host);
    let device = &publisher.published_name;
    let mut listener = self_hosted::Host::online(&host, device).await.unwrap();
    let issued = assist_status(&publisher, None).await.unwrap();
    let device = &issued.device;
    assert_eq!(issued.lifetime, AssistanceLifetime::DEFAULT);
    let password = issued.password.unwrap();
    let path = prepare_assist(&launcher_config, &service(&viewer), device, &password).unwrap();
    let mut settings: internet::Settings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    settings.consume_assistance_ticket(&launcher_config).unwrap();
    assert!(!path.exists());
    assert!(!path.with_extension("ticket").exists());
    assert!(!serde_json::to_string(&settings).unwrap().contains(password.as_str()));
    assert!(!format!("{settings:?}").contains(password.as_str()));

    let first = settings.clone();
    let mut first = self_hosted::join_assist(&first.self_hosted().unwrap(), device,
        first.assistance.as_ref().unwrap().password()).await.unwrap();
    assert!(assist_status(&publisher, None).await.unwrap().busy);
    first.transport.close().await;
    let mut second = self_hosted::join_assist(&settings.self_hosted().unwrap(), device,
        settings.assistance.as_ref().unwrap().password()).await.unwrap();
    assert_ne!(first.session, second.session);
    second.transport.close().await;
    timeout(Duration::from_secs(4), async {
        loop {
            let status = assist_status(&publisher, None).await.unwrap();
            if !status.busy {
                assert!(status.password.as_deref().map(String::as_str) == Some(password.as_str()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    for mode in AssistanceLifetime::CHOICES {
        let changed = assist_status(&publisher, Some(mode)).await.unwrap();
        assert_eq!(changed.lifetime, mode);
        let read = assist_status(&publisher, None).await.unwrap();
        assert_eq!(read.lifetime, mode);
        assert!(read.password.is_some() && read.password == changed.password);
        match mode {
            AssistanceLifetime::Once | AssistanceLifetime::Manual => assert_eq!(read.remaining_seconds, None),
            AssistanceLifetime::Timed { seconds } => {
                assert!(read.remaining_seconds.is_some_and(|n| n > 0 && n <= seconds));
            }
        }
    }
    let rotated = assist_status(&publisher, Some(AssistanceLifetime::Once)).await.unwrap();
    assert_eq!(rotated.lifetime, AssistanceLifetime::Once);
    assert_ne!(rotated.password.as_deref(), Some(&*password));
    listener.close().await;
    lab.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_account_server_reauthenticates_both_stores_without_moving_the_route() {
    use internet::test_support::{AccountLab, EMAIL, PASSWORD};
    let root = tempfile::tempdir().unwrap();
    let a = AccountLab::start(&root.path().join("one"), None).await.unwrap();
    let b = AccountLab::start(&root.path().join("two"), None).await.unwrap();
    let client = Directory(root.path().join("local"));
    let config = client.config("client");
    let local = config.at("device-trust");
    let protected = root.path().join("protected");
    let invite = enroll(&config, &a.base, Some(&a.ca), EMAIL, PASSWORD).await.unwrap();
    let original = enrollment::import(&local, &invite, false).unwrap();
    let old_host = enrollment::import(&protected, &invite, true).unwrap();
    let store = Store::open(&local).unwrap();
    let profile = store.remember_assistance("Helper", &original.id, "001002003").unwrap();
    let source = enrollment::ExistingService { address: original.address.clone(), name: original.name.clone() };
    source.check(&store.read().unwrap(), &b.base).unwrap();
    let next = enroll(&config, &b.base, Some(&b.ca), EMAIL, PASSWORD).await.unwrap();
    let host = enrollment::replace(&protected, &next, &source).unwrap();
    let replacement = enrollment::replace(&local, &next, &source).unwrap();
    assert_eq!(old_host.id, host.id);
    assert_eq!(original.id, replacement.id);
    assert_ne!(replacement.id, host.id);
    assert!(host.host_enabled && !replacement.host_enabled);
    assert_eq!(store.launch(&profile).unwrap().service.unwrap(), replacement);
    assert_ne!(original.certificate, replacement.certificate);
    let mut listener = self_hosted::Host::online(&service_endpoint(&host), &host.published_name).await.unwrap();
    assert!(assist_status(&replacement, None).await.unwrap().password.is_some());
    listener.close().await;
    b.close().await;
    a.close().await;
}

#[tokio::test]
async fn account_ownership_transfer_requires_the_original_key_and_keeps_local_pairing() {
    use crate::device_trust::{Permissions, TrustStore};
    use accounts::{Action, Permissions as AccountPermissions, Role};
    use internet::test_support::{AccountLab, EMAIL as OWNER, PASSWORD};

    let temp = tempfile::tempdir().unwrap();
    let root = Directory(temp.path().join("clients"));
    let lab = AccountLab::start(temp.path(), None).await.unwrap();
    let config = root.config("device");
    let trust_dir = config.at("device-trust");
    let trust = TrustStore::open(&trust_dir).unwrap();
    let other_config = root.config("other-key");
    let peer = TrustStore::open(other_config.at("device-trust"))
        .unwrap()
        .card("paired peer");
    trust.authorize(peer, Permissions::VIEW).unwrap();
    let key_before = std::fs::read(trust_dir.join("identity.pk8")).unwrap();
    let pairing_before = std::fs::read(trust_dir.join("peers.json")).unwrap();

    const TARGET: &str = "recipient@example.test";
    let ca = Some(lab.ca.as_path());
    let origin = lab.base.as_str();
    let manage = |action| manage(origin, ca, OWNER, PASSWORD, action);
    manage(Action::CreateAccount {
        email: TARGET.into(),
        password: PASSWORD.into(),
        role: Role::Member,
        permissions: AccountPermissions::default(),
    })
    .await
    .unwrap();
    manage(Action::CreateZone {
        email: TARGET.into(),
        zone: "studio".into(),
        within: false,
    })
    .await
    .unwrap();
    let old = enroll(&config, origin, ca, OWNER, PASSWORD).await.unwrap();
    let device = device_id(&old.url).unwrap();
    assert_eq!(device, trust.card("original device").id());
    let old_bearer = bearer(&hex::decode(old.token.as_str()).unwrap()).unwrap();
    let service = enrollment::import(&trust_dir, &old, true).unwrap();
    let peer_config = lab.enroll("old network peer").unwrap();
    let peer_id = device_id(&peer_config.url).unwrap();
    manage(Action::SetDeviceGrant {
        source: device.clone(),
        target: peer_id.clone(),
        allow: true,
    })
    .await
    .unwrap();
    manage(Action::RevokeDevice {
        device: device.clone(),
    })
    .await
    .unwrap();
    assert!(lab.db.authenticate(&old_bearer).is_err());

    let reserved = manage(Action::TransferDevice {
        device: device.clone(),
        source_email: OWNER.into(),
        target_email: TARGET.into(),
        name: "Transferred workstation".into(),
        zone: "studio".into(),
    })
    .await
    .unwrap();
    let pending: Vec<_> = reserved
        .devices
        .iter()
        .filter(|d| d.device == device)
        .collect();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].pending && !pending[0].revoked);
    assert_eq!(pending[0].email, TARGET);
    assert_eq!(pending[0].zone, "studio");

    let code = |error: anyhow::Error| {
        error
            .downcast_ref::<AccountDenial>()
            .unwrap()
            .code()
            .to_owned()
    };
    assert_eq!(
        code(
            enroll(&config, origin, ca, OWNER, PASSWORD)
                .await
                .err()
                .unwrap()
        ),
        "device_enrolled_to_other_account"
    );
    assert_eq!(
        code(
            enroll(&config, origin, ca, TARGET, PASSWORD)
                .await
                .err()
                .unwrap()
        ),
        "device_enrollment_inactive"
    );
    assert_eq!(
        code(
            claim(&other_config, origin, ca, TARGET)
                .await
                .err()
                .unwrap()
        ),
        "account_request_denied"
    );
    assert_eq!(
        code(claim(&config, origin, ca, OWNER).await.err().unwrap()),
        "account_request_denied"
    );
    assert!(lab
        .db
        .claim(TARGET, &device, "original device", &old_bearer)
        .is_err());

    let new = claim(&config, origin, ca, TARGET).await.unwrap();
    assert_eq!(device_id(&new.url).as_deref(), Some(device.as_str()));
    let new_bearer = bearer(&hex::decode(new.token.as_str()).unwrap()).unwrap();
    assert_eq!(lab.db.authenticate(&new_bearer).unwrap().email, TARGET);
    assert!(lab.db.authenticate(&old_bearer).is_err());
    assert!(!lab.db.allowed(&device, &peer_id).unwrap());
    let view = manage(Action::List).await.unwrap();
    assert!(view.grants.is_empty());
    let active = view.devices.iter().find(|d| d.device == device).unwrap();
    assert!(!active.pending && !active.revoked);
    assert_eq!(active.zone, "studio");
    assert_eq!(active.name, "Transferred workstation");
    let upgraded = enrollment::import(&trust_dir, &new, true).unwrap();
    assert_eq!(upgraded.id, service.id);
    assert_ne!(upgraded.token_file, service.token_file);
    assert!(key_before == std::fs::read(trust_dir.join("identity.pk8")).unwrap());
    assert_eq!(
        pairing_before,
        std::fs::read(trust_dir.join("peers.json")).unwrap()
    );
    lab.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn account_assistance_crosses_networks_decodes_then_retires_with_revocation() {
    run_relayed_assistance(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoked_assistance_relay_reports_a_decline_then_accepts_only_once() {
    run_relayed_assistance(true).await;
}

async fn run_relayed_assistance(previously_revoked: bool) {
    crate::install_crypto_provider();
    let root =
        Directory(std::env::temp_dir().join(format!("eclipse-account-wire-{}", Uuid::new_v4())));
    std::fs::create_dir(&root.0).unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let pem = root.0.join("cert.pem");
    std::fs::write(&pem, cert.cert.pem()).unwrap();
    let key = root.0.join("key.pem");
    std::fs::write(&key, cert.key_pair.serialize_pem()).unwrap();
    let db = root.0.join("accounts.json");
    const OWNER: &str = "owner@example.test";
    const GUEST: &str = "helper@example.test";
    const PW: &str = "generated-password-for-test";
    accounts::Store::new(db.clone())
        .bootstrap(OWNER, PW)
        .unwrap();
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = reservation.local_addr().unwrap();
    drop(reservation);
    let url = format!("wss://localhost:{}", bind.port());
    let (service_stop, stop) = watch::channel(false);
    let serving = tokio::spawn(server::serve_accounts(
        server::ListenerConfig {
            bind,
            certificate: pem.clone(),
            private_key: key,
            stun: vec![],
            trusted_web_origins: vec!["https://viewer.example.test".into()],
            admin_web_bind: None,
        },
        db,
        Some(internet::relay::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            public_ip: "127.0.0.1".parse().unwrap(),
            min_port: 52100,
            max_port: 52227,
        }),
        stop,
    ));
    timeout(Duration::from_secs(4), async {
        while tokio::net::TcpStream::connect(bind).await.is_err() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    manage(
        &url,
        Some(&pem),
        OWNER,
        PW,
        Action::CreateAccount {
            email: GUEST.into(),
            password: PW.into(),
            role: accounts::Role::Member,
            permissions: Default::default(),
        },
    )
    .await
    .unwrap();
    let gui = root.config("desktop");
    let protected = root.config("protected");
    let helper = root.config("helper");
    let host_invite = enroll(&gui, &url, Some(&pem), OWNER, PW).await.unwrap();
    let new_login = manage(&url, Some(&pem), GUEST, PW, Action::List).await.unwrap();
    assert_eq!(new_login.email, GUEST);
    let conflict = enroll(&gui, &url, Some(&pem), GUEST, PW)
        .await.err().expect("an enrolled device must not switch account ownership");
    assert_eq!(
        conflict.downcast_ref::<AccountDenial>().map(AccountDenial::code),
        Some("device_enrolled_to_other_account"),
    );
    let viewer_invite = enroll(&helper, &url, Some(&pem), GUEST, PW).await.unwrap();
    let install = |cfg: &Config, inv: &Enrollment, host| {
        enrollment::import(
            &cfg.at("device-trust"),
            inv,
            host,
        )
        .unwrap()
    };
    let host_service = install(
        &protected,
        &serde_json::from_slice::<Enrollment>(&serde_json::to_vec(&host_invite).unwrap()).unwrap(),
        true,
    );
    let host_gui = install(&gui, &host_invite, true);
    let viewer_service = install(&helper, &viewer_invite, false);
    let settings = |service: &Service| internet::Settings {
        device: service.published_name.clone(),
        server: service.address.clone(),
        server_ca: service.certificate.clone(),
        insecure_skip_verify: service.insecure_skip_verify,
        server_token: service.token_file.clone(),
        device_auth: true,
        ..Default::default()
    };
    let (approval, _requests) = mpsc::unbounded_channel();
    let access = Arc::new(Access {
        name: "Host".into(),
        store: TrustStore::open(protected.at("device-trust")).unwrap(),
        pairing: Arc::new(PairingControl::new(approval)),
        sessions: Arc::new(SessionGate::default()),
    });
    assert_ne!(access.store.card("Host").id(), host_service.published_name);
    let (hstop, rx) = watch::channel(false);
    let (status, mut online) = watch::channel(EndpointStatus::Starting);
    let (progress, _) = watch::channel(native::HostStatus::Starting);
    let sharing = native::SharingConfig {
        encoder_tuning: Default::default(),
        session: None,
        video_policy: None,
        codec: native::VideoCodec::H264,
        rate_control: Default::default(),
        source: native::CaptureSource::Synthetic {
            width: 320,
            height: 180,
            fps: 30,
        },
        fps: 30,
        bitrate_kbps: 500,
        encoder: native::EncoderPreference::Software,
        session_limit: None,
        allow_input: false,
        audio: None,
        clipboard: None,
    };
    let hosting = tokio::spawn(crate::device_internet::listen(
        settings(&host_service),
        protected.clone(),
        sharing,
        access.clone(),
        rx,
        status,
        progress,
        None,
    ));
    timeout(
        Duration::from_secs(5),
        online.wait_for(|s| *s == EndpointStatus::Ready),
    )
    .await
    .unwrap()
    .unwrap();
    let guest_endpoint = settings(&viewer_service).self_hosted().unwrap();
    let host_id = &host_service.published_name;
    assert!(self_hosted::directory(&guest_endpoint)
        .await
        .unwrap()
        .is_empty());
    assert!(self_hosted::join(&guest_endpoint, host_id).await.is_err());
    // An explicit notice reaches the owning host without reserving a session,
    // disclosing the target's presence, or establishing trust.
    let locator = super::super::assistance_code::short_id(host_id).unwrap();
    assert!(request_assistance(&host_gui, &locator).await.is_err());
    request_assistance(&viewer_service, &locator).await.unwrap();
    let notice = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(notice) = access.pairing.assistance_notice() { break notice }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_eq!(notice.address, host_gui.address);
    assert_eq!(notice.requester, super::super::assistance_code::short_id(&viewer_service.published_name).unwrap());
    assert!(access.pairing.assistance_review().is_none());
    assert!(self_hosted::join(&guest_endpoint, host_id).await.is_err());
    let viewer_card = TrustStore::open(helper.at("device-trust")).unwrap().card("Viewer");
    let review = async |allow: bool| {
        timeout(Duration::from_secs(12), async {
            loop {
                if let Some(prompt) = access.pairing.assistance_review() {
                    assert_eq!(prompt.device.id(), viewer_card.id());
                    assert!(access.sessions.sessions().is_empty());
                    assert!(access.peer_permissions(&viewer_card.id()).unwrap().is_none());
                    access.pairing.review_assistance(prompt.id, allow).unwrap();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("verified assistance must reach the local owner");
    };
    if previously_revoked {
        access.store.remember(viewer_card.clone()).unwrap();
        access.store.revoke(&viewer_card.id()).unwrap();
        let issued = assist_status(&host_gui, None).await.unwrap();
        let file = prepare_assist(&helper, &viewer_service, &locator, issued.password.as_ref().unwrap()).unwrap();
        let mut session: internet::Settings = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        session.path_policy = internet::PathPolicy::RelayOnly;
        let stats = Arc::new(crate::media::MediaStats::default());
        let (frames, _observed) = crate::media::frame_channel();
        let (_vstop, stop) = watch::channel(false);
        let request = internet::view(session, helper.clone(), frames, stats.clone(), stop, None);
        let (result, ()) = tokio::join!(timeout(Duration::from_secs(15), request), review(false));
        let error = result.unwrap().err().expect("a declined connection must close");
        let reason = uu_i18n::text("此设备的授权已撤销，被控端未同意本次临时协助");
        assert!(error.chain().any(|e| e.to_string() == reason), "unexpected decline: {error:#}");
        assert_eq!(stats.decoded_total.load(Ordering::Relaxed), 0);
        assert!(access.store.peer(&viewer_card.id()).unwrap().unwrap().revoked);
        timeout(Duration::from_secs(5), async {
            while assist_status(&host_gui, None).await.unwrap().busy {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }).await.expect("the declined session should have retired");
    }
    let issued = assist_status(&host_gui, Some(AssistanceLifetime::Once)).await.unwrap();
    let short = issued.device;
    assert_eq!(short, super::super::assistance_code::short_id(host_id).unwrap());
    assert_eq!(short.len(), 9);
    let password = issued.password.unwrap();
    assert_eq!(password.len(), 8);
    assert!(super::super::assistance_code::is_password(&password));
    let path = prepare_assist(&helper, &viewer_service, &short.to_ascii_lowercase(), &password.to_ascii_lowercase()).unwrap();
    let mut session: internet::Settings =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(session.device, short);
    session.expected_peer = Some(access.store.card("Host").id());
    session.path_policy = internet::PathPolicy::RelayOnly;
    let stats = Arc::new(crate::media::MediaStats::default());
    stats.connection.request();
    let (frames, mut observed) = crate::media::frame_channel();
    let (_vstop, vrx) = watch::channel(false);
    let mut viewer = tokio::spawn(internet::view(
        session,
        helper.clone(),
        frames,
        stats.clone(),
        vrx,
        None,
    ));
    if previously_revoked { review(true).await; }
    timeout(Duration::from_secs(15), async {
        while stats.decoded_total.load(Ordering::Relaxed) < 8
            || !stats
                .connection
                .request()
                .selected
                .is_some_and(|path| path.relayed())
        {
            if viewer.is_finished() {
                panic!(
                    "assistance session ended before relayed video: {:?}",
                    (&mut viewer).await
                );
            }
            while observed.try_recv().is_ok() {}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let privacy = stats
        .remote_privacy
        .snapshot()
        .status
        .expect("native session must advertise its privacy capabilities");
    assert!(
        !privacy.can_change && !privacy.screen_owned && !privacy.mute_owned,
        "one-session assistance cannot change physical outputs with its keyboard permission alone"
    );
    assert!(!path.exists());
    assert!(assist_status(&host_gui, None).await.unwrap().busy);
    let p = access
        .peer_permissions(&viewer_service.published_name)
        .unwrap()
        .unwrap()
        .1;
    assert!(p.control && !p.details().manage_server && !p.details().clipboard);
    if previously_revoked {
        assert!(access.store.peer(&viewer_card.id()).unwrap().unwrap().revoked);
    } else {
        assert!(access.store.peers().unwrap().is_empty());
    }
    manage(
        &url,
        Some(&pem),
        GUEST,
        PW,
        Action::RevokeDevice {
            device: viewer_service.published_name.clone(),
        },
    )
    .await
    .unwrap();
    let _ = timeout(Duration::from_secs(12), viewer)
        .await
        .expect("revoking viewer must close even an established media session")
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while !access.sessions.sessions().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let next = assist_status(&host_gui, None).await.unwrap();
    assert!(!next.busy);
    assert!(next.password.as_ref().is_some_and(|next| next.as_str() != password.as_str()));
    assert!(self_hosted::directory(&guest_endpoint).await.is_err());
    assert!(access
        .peer_permissions(&viewer_service.published_name)
        .unwrap()
        .is_none());
    assert!(TrustStore::open(helper.at("device-trust"))
        .unwrap()
        .peers()
        .unwrap()
        .is_empty());
    if previously_revoked {
        assert!(access.store.peer(&viewer_card.id()).unwrap().unwrap().revoked);
        assert!(access.claim(&viewer_card.id()).is_err());
    }
    hstop.send_replace(true);
    hosting.await.unwrap();
    service_stop.send_replace(true);
    serving.await.unwrap().unwrap();
}

#[test]
fn assistance_failures_do_not_echo_the_server_or_confuse_busy_and_denied() {
    assert_ne!(assistance_error("assistance_busy"), assistance_error("assistance_denied"));
    assert_ne!(assistance_error("rate_limited"), assistance_error("connection_denied"));
    assert_eq!(assistance_error("untrusted <server>"), assistance_error(""));
}

#[test]
fn account_root_cannot_be_presented_as_a_bearer_to_another_endpoint() {
    let root =
        Directory(std::env::temp_dir().join(format!("eclipse-account-root-{}", Uuid::new_v4())));
    let config = root.config("client");
    let address = format!(
        "wss://one.example.test/v1/signal?account={}",
        "1".repeat(64)
    );
    let local = "ab".repeat(32);
    let file = config.at("credential");
    crate::private_file::write_atomic(&file, &credential_record(&address, &local).unwrap())
        .unwrap();
    let mut service = Endpoint {
        url: address,
        ca_file: None,
        insecure_skip_verify: false,
        token_file: file,
    };
    assert_ne!(*wire_token(&service).unwrap(), local);
    service.url = service.url.replace("one.example", "two.example");
    assert!(wire_token(&service).is_err());
    service.url = String::from("wss://one.example.test/v1/signal");
    assert!(wire_token(&service).is_err());
}

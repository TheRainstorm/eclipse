use super::*;
use crate::{
    device_auth::{PairApproval, PairingControl},
    device_internet::EndpointStatus,
    device_trust::{Permissions, TrustStore},
    internet::{self, account_client, accounts, enrollment, self_hosted},
    native,
    shared_host::{Access, SessionGate},
    Config as AppConfig,
};
use futures_util::{SinkExt, StreamExt};
use std::{net::SocketAddr, path::Path, sync::Arc};
use tokio_tungstenite::{tungstenite::client::IntoClientRequest, Connector};

const APP: &str = "https://viewer.example.test";
use crate as corelib;
#[path = "web_fixture.rs"]
mod fixture;
use fixture::{profile, settings, Lab};
async fn socket(base: &str, ca: &Path, origin: &str) -> Result<self_hosted::Socket> {
    let mut request = format!("{base}/v1/signal").into_client_request()?;
    request.headers_mut().insert("origin", origin.parse()?);
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(ca)? {
        roots.add(c?)?;
    }
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_tungstenite::connect_async_tls_with_config(
        request,
        Some(ws_config()),
        true,
        Some(Connector::Rustls(Arc::new(tls))),
    )
    .await?
    .0)
}
async fn event(ws: &mut self_hosted::Socket) -> Result<Event> {
    self_hosted::receive(ws).await
}
fn parts(link: &account_client::BrowserLink) -> std::collections::HashMap<String, String> {
    let url = url::Url::parse(&link.url).unwrap();
    url::form_urlencoded::parse(url.fragment().unwrap().as_bytes())
        .into_owned()
        .collect()
}
async fn guest(
    lab: &Lab,
    link: &account_client::BrowserLink,
    browser: &TrustStore,
) -> Result<(self_hosted::Socket, String, Vec<RTCIceServer>)> {
    let p = parts(link);
    let mut ws = socket(&lab.server, &lab.ca, APP).await?;
    ensure!(
        matches!(event(&mut ws).await?, Event::BrowserChallenge { .. }),
        "missing login challenge"
    );
    self_hosted::send_request(
        &mut ws,
        &Request::RedeemLink {
            version: 1,
            id: link.id,
            target: p["target"].clone(),
            secret: p["secret"].clone(),
            card: browser.card("Ephemeral viewer"),
        },
    )
    .await?;
    let Event::BrowserProof { message } = event(&mut ws).await? else {
        anyhow::bail!("redeem denied")
    };
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let bytes = URL_SAFE_NO_PAD.decode(message)?;
    let values: serde_json::Value = serde_json::from_slice(&bytes)?;
    ensure!(
        values[1] == lab.server
            && values[3] == link.id.to_string()
            && values[4] == p["target"]
            && values[5] == browser.card("Ephemeral viewer").id()
            && values[6] == "view",
        "wrong guest scope"
    );
    self_hosted::send_request(
        &mut ws,
        &Request::Proof {
            signature: browser.sign(&bytes),
        },
    )
    .await?;
    let Event::Session { session, turn, .. } = event(&mut ws).await? else {
        anyhow::bail!("guest proof rejected")
    };
    Ok((ws, session, turn))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_origin_account_proof_and_single_use_link_share_real_wss_leases() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let root = folder.path();
    let lab = Lab::new(root, APP).await?;
    let (_protected, owner, daemon) = lab.host_services(root).await?;
    let cfg = settings(&daemon).self_hosted()?;
    let mut host =
        self_hosted::Listener::online_named(&cfg, &daemon.published_name, "Online host").await?;
    ensure!(
        socket(&lab.server, &lab.ca, "https://untrusted.example.test")
            .await
            .is_err(),
        "untrusted Origin accepted"
    );
    let link = account_client::create_browser_link(&owner, &format!("{APP}/client/"), 120).await?;
    let fields = parts(&link);
    assert_ne!(fields["target"], fields["host"]);
    let user = TrustStore::open(root.join("viewer"))?;
    let (a, b) = tokio::join!(guest(&lab, &link, &user), guest(&lab, &link, &user));
    assert_ne!(a.is_ok(), b.is_ok());
    let (mut ws, session, turn) = a.or(b)?;
    let mut offered = timeout(Duration::from_secs(5), host.accept()).await??;
    let grant = offered
        .transport
        .browser_grant()
        .context("missing host grant")?;
    assert_eq!(grant.viewer, user.card("Test").id());
    assert!(grant.profile.is_none());
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    assert!(URL_SAFE_NO_PAD.encode(grant.key) == fields["key"]);
    assert_eq!(session, offered.session);
    self_hosted::send_request(
        &mut ws,
        &Request::Signal {
            session: session.clone(),
            body: serde_json::json!({"fixture":true}),
        },
    )
    .await?;
    assert_eq!(
        offered.transport.receive().await?,
        serde_json::json!({"fixture":true})
    );
    let ice = &turn[0];
    let addr: SocketAddr = ice.urls[0]
        .strip_prefix("turn:")
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .parse()?;
    async fn allocation(
        addr: SocketAddr,
        ice: &RTCIceServer,
    ) -> Result<webrtc::turn::client::Client> {
        let c = webrtc::turn::client::Client::new(webrtc::turn::client::ClientConfig {
            stun_serv_addr: addr.to_string(),
            turn_serv_addr: addr.to_string(),
            username: ice.username.clone(),
            password: ice.credential.clone(),
            realm: "eclipse-account-relay".into(),
            software: String::new(),
            rto_in_ms: 30,
            conn: Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await?),
            vnet: None,
        })
        .await?;
        c.listen().await?;
        Ok(c)
    }
    let c = allocation(addr, ice).await?;
    let _live = c.allocate().await?;
    account_client::revoke_browser_link(&owner, Some(link.id)).await?;
    assert!(timeout(Duration::from_secs(3), offered.transport.receive())
        .await?
        .is_err());
    let denied = allocation(addr, ice).await?;
    assert!(timeout(Duration::from_secs(3), denied.allocate())
        .await?
        .is_err());
    assert!(guest(&lab, &link, &user).await.is_err());
    assert!(c.close().await.is_ok());
    let _ = denied.close().await;
    let mut bad = socket(&lab.server, &lab.ca, APP).await?;
    let _ = event(&mut bad).await?;
    self_hosted::send_request(&mut bad, &Request::Directory { version: 1 }).await?;
    assert!(matches!(event(&mut bad).await?, Event::Error { .. }));
    host.close().await;
    lab.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "interactive Chromium account fixture"]
async fn browser_account_fixture() -> Result<()> {
    fixture::run().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegated_device_proofs_are_scoped_to_service_card_bearer_and_fresh_challenge(
) -> Result<()> {
    use crate::internet::account_client::{sign_signal, wire_token};
    let folder = tempfile::tempdir()?;
    let lab = Lab::new(folder.path(), APP).await?;
    let (protected, owner, daemon) = lab.host_services(folder.path()).await?;
    let cfg = settings(&daemon).self_hosted()?;
    let media = TrustStore::open(protected.at("device-trust"))?.card("Protected");
    assert_ne!(media.id(), owner.published_name);
    let auth = |nonce: &str| {
        let bearer = wire_token(&cfg)?;
        let (card, delegate, proof) = sign_signal(&cfg, nonce, &lab.server, &bearer)?;
        Ok::<_, anyhow::Error>(Request::Authenticate {
            version: 1,
            card,
            bearer: bearer.to_string(),
            proof,
            delegate,
        })
    };
    let mut normal = socket(&lab.server, &lab.ca, APP).await?;
    let Event::BrowserChallenge { nonce: first, .. } = event(&mut normal).await? else {
        unreachable!()
    };
    self_hosted::send_request(&mut normal, &auth(&first)?).await?;
    assert!(
        matches!(event(&mut normal).await?,Event::Authenticated{device} if device==owner.published_name)
    );
    self_hosted::send_request(
        &mut normal,
        &Request::Host {
            version: 3,
            device: owner.published_name.clone(),
            instance: uuid::Uuid::new_v4(),
            media_host: media.id(),
        },
    )
    .await?;
    assert!(matches!(event(&mut normal).await?, Event::Error { .. }));
    for mutation in ["replay", "attestation", "foreign"] {
        let mut ws = socket(&lab.server, &lab.ca, APP).await?;
        let Event::BrowserChallenge { nonce, .. } = event(&mut ws).await? else {
            unreachable!()
        };
        let mut msg = auth(if mutation == "replay" { &first } else { &nonce })?;
        if let Request::Authenticate {
            delegate: Some(cert),
            bearer,
            ..
        } = &mut msg
        {
            if mutation == "attestation" {
                cert.signature = "00".repeat(64);
            }
            if mutation == "foreign" {
                assert!(cert
                    .verify("wss://another.example.test", &cert.card.id(), bearer)
                    .is_err());
                cert.key = "ef".repeat(32);
            }
        } else {
            panic!("protected daemon must use an explicit delegation");
        }
        self_hosted::send_request(&mut ws, &msg).await?;
        assert!(matches!(event(&mut ws).await?, Event::Error { .. }));
    }
    // Enroll again using the original GUI device key. The old root and its
    // correctly signed public delegation immediately lose broker admission.
    let gui = profile(folder.path(), "gui");
    let invite =
        account_client::enroll(&gui, &lab.server, Some(&lab.ca), &lab.email, &lab.password).await?;
    assert!(self_hosted::authenticated(&cfg).await.is_err());
    let new = enrollment::import(&protected.at("device-trust"), &invite, true)?;
    assert!(self_hosted::authenticated(&settings(&new).self_hosted()?)
        .await
        .is_ok());
    lab.shutdown().await;
    Ok(())
}

//! WSS admission. Native and browser account clients prove possession of the
//! same registered identity. A link is a single viewer route, not an account.
use super::{account, Event, Membership, Request, State, ViewerAccess};
use crate::{
    device_trust::PublicDevice,
    internet::browser_grants::{Audience, BrowserGrants, BrowserShareProfile, Owner},
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::{SinkExt, StreamExt};
use serde::{de::DeserializeOwned, Serialize};
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};
use uuid::Uuid;

pub(crate) fn https_origin(text: &str) -> Result<String> {
    let u = url::Url::parse(text)?;
    ensure!(
        u.scheme() == "https"
            && u.host().is_some()
            && !text.contains('*')
            && u.username().is_empty()
            && u.password().is_none()
            && u.path() == "/"
            && u.query().is_none()
            && u.fragment().is_none(),
        "expected an exact HTTPS web origin"
    );
    Ok(u.origin().ascii_serialization())
}
pub(super) fn service_origin(host: &str) -> Result<String> {
    ensure!(
        !host.is_empty() && !host.contains(['/', '\\', '@', '?', '#']),
        "invalid service authority"
    );
    let u = url::Url::parse(&format!("wss://{host}"))?;
    ensure!(u.host().is_some(), "invalid service authority");
    Ok(u.origin().ascii_serialization())
}

/// Verified again by the native host, independently of the account broker.
#[derive(Clone, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostPermit {
    pub grant: Uuid,
    pub expires: u64,
    pub signature: String,
    pub media_host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<BrowserShareProfile>,
}
pub(crate) fn permit_message(
    service: &str,
    target: &str,
    media: &str,
    instance: Uuid,
    grant: Uuid,
    expires: u64,
    profile: Option<&BrowserShareProfile>,
) -> Result<Vec<u8>> {
    if let Some(profile) = profile {
        profile.validate()?;
        return Ok(serde_json::to_vec(&(
            "eclipse-browser-host-permit-v2", service, target, media, instance, grant, expires, profile,
        ))?);
    }
    Ok(serde_json::to_vec(&(
        "eclipse-browser-host-permit-v1",
        service,
        target,
        media,
        instance,
        grant,
        "view",
        expires,
    ))?)
}
pub(super) struct Login {
    pub service: String,
    pub card: PublicDevice,
    pub web: Option<String>,
}
pub(super) struct Host {
    pub grants: BrowserGrants,
    pub owner: Owner,
    pub origin: String,
    pub invite: Option<(String, HostPermit)>,
    pub media_host: String,
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    event: &impl Serialize,
) -> Result<()> {
    timeout(
        Duration::from_secs(4),
        ws.send(Message::Text(serde_json::to_string(event)?)),
    )
    .await??;
    Ok(())
}
async fn read<S: AsyncRead + AsyncWrite + Unpin, T: DeserializeOwned>(
    ws: &mut WebSocketStream<S>,
) -> Result<T> {
    let frame = timeout(Duration::from_secs(10), ws.next())
        .await?
        .context("missing response")??;
    let s = frame.to_text()?;
    ensure!(s.len() <= 16 * 1024, "oversized authentication response");
    serde_json::from_str(s).map_err(|_| anyhow::anyhow!("invalid authentication response"))
}
async fn prove<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    bytes: &[u8],
) -> Result<String> {
    send(
        ws,
        &Event::BrowserProof {
            message: URL_SAFE_NO_PAD.encode(bytes),
        },
    )
    .await?;
    let Request::Proof { signature } = read(ws).await? else {
        anyhow::bail!("expected browser proof")
    };
    Ok(signature)
}

pub(super) async fn signal<S: AsyncRead + AsyncWrite + Unpin>(
    mut ws: WebSocketStream<S>,
    state: State,
    service: Arc<account::Service>,
    origin: String,
    web: Option<String>,
    ip: IpAddr,
) -> Result<()> {
    let nonce = hex::encode(rand::random::<[u8; 32]>());
    send(
        &mut ws,
        &Event::BrowserChallenge {
            service: origin.clone(),
            nonce: nonce.clone(),
        },
    )
    .await?;
    let key = format!("signal:{ip}");
    service.attempt(key.clone(), 60)?;
    match read::<_, Request>(&mut ws).await? {
        Request::Authenticate {
            version: 1,
            card,
            bearer,
            proof,
            delegate,
        } => {
            let result = (|| -> Result<_> {
                let binding = service.bind(&bearer)?;
                ensure!(card.id() == binding.device, "invalid device");
                let message = uu_proto::auth::signal_proof(&nonce, &origin, &card.id(), &bearer);
                if let Some(cert) = delegate {
                    cert.verify(&origin, &card.id(), &bearer)?;
                    let signer = PublicDevice {
                        name: "Account signer".into(),
                        public_key: cert.key,
                    };
                    signer.verify(&message, &proof)?;
                } else {
                    card.verify(&message, &proof)?;
                }
                Ok(binding)
            })();
            let Ok(binding) = result else {
                send(
                    &mut ws,
                    &Event::Error {
                        code: "unauthorized".into(),
                    },
                )
                .await?;
                return Ok(());
            };
            service.succeeded(&key);
            send(
                &mut ws,
                &Event::Authenticated {
                    device: binding.device.clone(),
                },
            )
            .await?;
            super::handle(
                ws,
                state,
                binding,
                Login {
                    service: origin,
                    card,
                    web,
                },
            )
            .await
        }
        Request::RedeemLink {
            version,
            target,
            id,
            secret,
            card,
        } if matches!(version, 1 | 2) => {
            let app = web.context("trusted web origin required")?;
            let prepared = (|| -> Result<_> {
                let rooms = state.rooms.lock().unwrap();
                let host = rooms.hosts.get(&target).context("invalid link")?;
                let link = host.links.as_ref().context("invalid link")?;
                ensure!(
                    link.origin == origin
                        && link
                            .invite
                            .as_ref()
                            .is_some_and(|(site, permit)| permit.grant == id && site == &app
                                && (version == 2) == permit.profile.is_some()),
                    "invalid link"
                );
                link.grants.challenge(&target, id, &secret, card)
            })();
            let Ok(challenge) = prepared else {
                send(
                    &mut ws,
                    &Event::Error {
                        code: "invalid_invitation".into(),
                    },
                )
                .await?;
                return Ok(());
            };
            let proof = prove(&mut ws, challenge.signing_bytes()).await?;
            let (tx, rx) = mpsc::channel(16);
            let granted = (|| -> Result<(Membership, watch::Receiver<bool>)> {
                let mut rooms = state.rooms.lock().unwrap();
                let host = rooms.hosts.get_mut(&target).context("invalid link")?;
                let links = host.links.as_ref().context("invalid link")?;
                let lease = links.grants.redeem(challenge, &proof)?;
                let stop = lease.cancellation();
                let member = state.join_room(
                    host,
                    target,
                    tx,
                    ViewerAccess::Link { id, view: lease },
                    None,
                )?;
                Ok((member, stop))
            })();
            let Ok((member, stop)) = granted else {
                send(
                    &mut ws,
                    &Event::Error {
                        code: "invalid_invitation".into(),
                    },
                )
                .await?;
                return Ok(());
            };
            service.succeeded(&key);
            super::pump(ws, state, member, rx, None, Some(stop)).await
        }
        _ => {
            send(
                &mut ws,
                &Event::Error {
                    code: "authentication_required".into(),
                },
            )
            .await
        }
    }
}

pub(super) async fn share_control<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    state: &State,
    account: &account::Binding,
    request: Request,
) -> Result<()> {
    account.verify()?;
    let id = &account.device;
    match request {
        Request::CreateLink {
            version,
            lifetime_seconds,
            web_origin,
            profile,
        } if matches!((version, profile.is_some()), (1, false) | (2, true)) => {
            let web = https_origin(&web_origin)?;
            ensure!(
                account.allows_origin(&web),
                "web origin is not trusted by this server"
            );
            let (c, media_host) = {
                let rooms = state.rooms.lock().unwrap();
                let link = rooms
                    .hosts
                    .get(id)
                    .and_then(|h| h.links.as_ref())
                    .context("host_offline")?;
                (
                    link.grants.prepare(
                        &link.owner,
                        Audience::FirstBrowser,
                        Duration::from_secs(u64::from(lifetime_seconds)),
                        profile.as_ref().map(|profile| (profile, web.as_str())),
                    )?,
                    link.media_host.clone(),
                )
            };
            send(
                ws,
                &Event::HostApproval {
                    message: URL_SAFE_NO_PAD.encode(c.signing_bytes()),
                    media_host: media_host.clone(),
                },
            )
            .await?;
            let Request::ApproveLink {
                signature: proof,
                permit,
            } = read(ws).await?
            else {
                anyhow::bail!("expected local host approval")
            };
            ensure!(
                permit.grant == c.id && permit.media_host == media_host && permit.profile == profile,
                "invalid host approval"
            );
            let event = {
                let mut rooms = state.rooms.lock().unwrap();
                let link = rooms
                    .hosts
                    .get_mut(id)
                    .and_then(|h| h.links.as_mut())
                    .context("host_offline")?;
                let issued = link.grants.issue(&link.owner, c, &proof)?;
                link.invite = Some((web, permit));
                Event::LinkCreated {
                    id: issued.id,
                    target: issued.target,
                    secret: issued.secret.to_string(),
                }
            };
            send(ws, &event).await
        }
        Request::RevokeLink { id: grant } => {
            {
                let mut rooms = state.rooms.lock().unwrap();
                let host = rooms.hosts.get_mut(id).context("host_offline")?;
                let link = host.links.as_mut().context("host_offline")?;
                let current = link.grants.current(&link.owner);
                ensure!(
                    grant.is_none() || current.is_none() || current == grant,
                    "invitation not owned"
                );
                if let Some(current) = current {
                    link.grants.revoke(&link.owner, current)?;
                }
                link.invite = None;
                let session = host.viewers.iter().find_map(|(session, v)| {
                    matches!(v.access,ViewerAccess::Link{id,..} if Some(id)==current)
                        .then(|| session.clone())
                });
                if let Some(session) = session {
                    if let Some(viewer) = host.remove_session(&session) {
                        super::notify_ended(&host.tx, session.clone());
                        super::notify_ended(&viewer.tx, session);
                    }
                }
            }
            send(ws, &Event::LinkRevoked).await
        }
        _ => anyhow::bail!("invalid share command"),
    }
}

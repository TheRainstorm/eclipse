//! One-session device proofs for an assistance password exchanged out of band.
//! The relay knows only the routing code. The independent proof key binds
//! the native device cards to this DTLS bootstrap.
use super::*;

// A human password must never be used directly as the confirmation key.
// Use the same balanced PAKE and roles as device pairing, then bind the
// result to this specific DTLS connection and both authenticated cards.
async fn exchange(
    io: &mut dyn AuthIo,
    host: bool,
    password: &[u8],
    viewer: &PublicDevice,
    server: &PublicDevice,
    ctx: &[u8],
) -> Result<Zeroizing<Vec<u8>>> {
    let a = Identity::new(viewer.id().as_bytes());
    let b = Identity::new(server.id().as_bytes());
    let password = Password::new(password);
    let (state, ours) = if host {
        Spake2::<Ed25519Group>::start_b(&password, &a, &b)
    } else {
        Spake2::<Ed25519Group>::start_a(&password, &a, &b)
    };
    let message = Message::Pake { share: hex::encode(&ours) };
    let theirs = if host {
        let peer = share(receive(io).await?)?;
        send(io, message).await?;
        peer
    } else {
        send(io, message).await?;
        share(receive(io).await?)?
    };
    let shared = Zeroizing::new(state.finish(&theirs).map_err(|_| Rejection::AuthenticationFailed)?);
    let (first, second) = if host { (&theirs, &ours) } else { (&ours, &theirs) };
    let mut derive = Hmac::<Sha256>::new_from_slice(&shared)?;
    derive.update(b"eclipse-assistance-pake-v1\0");
    derive.update(ctx);
    derive.update(first);
    derive.update(second);
    Ok(Zeroizing::new(derive.finalize().into_bytes()[..16].to_vec()))
}

fn tag(key: &[u8], ctx: &[u8], host: bool) -> Result<Hmac<Sha256>> {
    uu_proto::auth::assistance_confirmation(key, ctx, host)
}

pub(crate) async fn authenticate(
    io: &mut dyn AuthIo,
    store: &TrustStore,
    name: &str,
    binding: &[u8],
    key: &[u8],
    host_pairing: Option<&PairingControl>,
    expected_peer: Option<&str>,
) -> Result<AuthenticatedPeer> {
    let permissions = Permissions::CONTROL.with_details(crate::device_trust::PermissionDetails {
        keyboard: true,
        mouse: true,
        ..Default::default()
    });
    let result = authenticate_scoped(
        io,
        store,
        name,
        binding,
        key,
        host_pairing,
        permissions,
        expected_peer,
        Purpose::Assistance,
    )
    .await;
    if let Err(error) = &result {
        if host_pairing.is_some() {
            // The viewer must not receive raw local errors or grant metadata.
            let reason = error
                .downcast_ref::<Rejection>()
                .cloned()
                .unwrap_or(Rejection::AuthenticationFailed);
            let _ = send(io, Message::Rejected { reason }).await;
        }
    }
    if host_pairing.is_none()
        && result
            .as_ref()
            .is_err_and(|e| e.downcast_ref::<Rejection>().is_none())
    {
        return result.context(uu_i18n::text("远程协助认证中断，请核对临时密码和设备身份。如果被控端撤销过授权，请在被控端确认本次协助"));
    }
    result
}
pub(crate) async fn browser_link(
    io: &mut dyn AuthIo,
    store: &TrustStore,
    name: &str,
    binding: &[u8],
    key: &[u8],
    expected_viewer: &str,
    pairing: &PairingControl,
    profile: Option<&crate::internet::account_client::BrowserShareProfile>,
) -> Result<AuthenticatedPeer> {
    let permissions = profile.map_or(Permissions::VIEW, |profile| profile.permissions());
    authenticate_scoped(
        io,
        store,
        name,
        binding,
        key,
        Some(pairing),
        permissions,
        Some(expected_viewer),
        Purpose::Browser {
            describe_permissions: profile.is_some(),
        },
    )
    .await
}
#[derive(Clone, Copy)]
enum Purpose {
    Assistance,
    Browser { describe_permissions: bool },
}

async fn authenticate_scoped(
    io: &mut dyn AuthIo,
    store: &TrustStore,
    name: &str,
    binding: &[u8],
    key: &[u8],
    host_pairing: Option<&PairingControl>,
    permissions: Permissions,
    expected_peer: Option<&str>,
    purpose: Purpose,
) -> Result<AuthenticatedPeer> {
    let host = host_pairing.is_some();
    let card = store.card(name);
    let our_nonce = nonce();
    let our_hello = Message::Hello {
        version: 2,
        host,
        device: card.clone(),
        nonce: our_nonce.clone(),
        resumable: false,
    };
    let (remote, remote_nonce, _) = if host {
        let msg = hello(receive(io).await?, false)?;
        send(io, our_hello).await?;
        msg
    } else {
        send(io, our_hello).await?;
        hello(receive(io).await?, true)?
    };
    ensure!(
        expected_peer.is_none_or(|id| id == remote.id()),
        "{}",
        uu_i18n::text("目标设备身份发生变化，请核实后重新配对")
    );
    ensure!(card.id() != remote.id(), "不能远程协助本机");
    // Never accept a revoked host or browser identity. Only the local owner
    // can explicitly re-authorize one verified native assistance request.
    let may_review = host && matches!(purpose, Purpose::Assistance);
    if !may_review {
        ensure!(
            !store.peer(&remote.id())?.is_some_and(|p| p.revoked),
            "{}",
            uu_i18n::text("设备授权已撤销，请先在本机重新确认对方身份")
        );
    }
    let ctx = if host {
        context(binding, &remote, &card, &remote_nonce, &our_nonce)?
    } else {
        context(binding, &card, &remote, &our_nonce, &remote_nonce)?
    };
    let session_key;
    let key = match (purpose, key.len()) {
        (Purpose::Assistance, crate::internet::assistance_code::PASSWORD_LEN) => {
            let (viewer, server) = if host { (&remote, &card) } else { (&card, &remote) };
            session_key = exchange(io, host, key, viewer, server, &ctx).await?;
            session_key.as_slice()
        }
        (Purpose::Browser { .. }, 16) => key,
        _ => anyhow::bail!(Rejection::AuthenticationFailed),
    };
    let payload = proof(&ctx, host, host.then_some(permissions))?;
    let signature = store.sign(&payload);
    let our_proof = if matches!(
        purpose,
        Purpose::Browser {
            describe_permissions: true
        }
    ) {
        Message::Granted {
            signature,
            permissions,
        }
    } else {
        Message::Proof { signature }
    };
    let our_tag = Message::Confirm {
        tag: hex::encode(tag(key, &ctx, host)?.finalize().into_bytes()),
    };
    if !host {
        send(io, our_tag).await?;
        send(io, our_proof).await?;
        check_tag(receive(io).await?, tag(key, &ctx, true)?)
            .map_err(|_| Rejection::AssistanceIncorrect)?;
        let Message::Proof { signature } = receive(io).await? else {
            anyhow::bail!("缺少协助设备签名")
        };
        remote.verify(&proof(&ctx, true, Some(permissions))?, &signature)?;
    } else {
        check_tag(receive(io).await?, tag(key, &ctx, false)?)
            .map_err(|_| Rejection::AssistanceIncorrect)?;
        let Message::Proof { signature } = receive(io).await? else {
            anyhow::bail!("缺少协助设备签名")
        };
        remote.verify(&proof(&ctx, false, None)?, &signature)?;
        if store.peer(&remote.id())?.is_some_and(|peer| peer.revoked) {
            ensure!(may_review, Rejection::AssistanceDeclined);
            host_pairing
                .context("missing host approval channel")?
                .confirm_assistance(remote.clone(), io)
                .await?;
        }
        send(io, our_tag).await?;
        send(io, our_proof).await?;
    }
    let temporary =
        host_pairing.map(|pairing| pairing.grant_temporary(remote.clone(), permissions));
    Ok(AuthenticatedPeer {
        device: remote,
        permissions,
        temporary,
    })
}

//! One-session device proofs for an assistance password exchanged out of band.
//! The relay knows the routing code, but never sees this independent 128-bit
//! key. Both proofs bind the native device cards to this DTLS bootstrap.
use super::*;

fn tag(key: &[u8], ctx: &[u8], host: bool) -> Result<Hmac<Sha256>> {
    ensure!(key.len() == 16, "无效的协助密钥");
    let mut mac = Hmac::<Sha256>::new_from_slice(key)?;
    mac.update(b"eclipse-assist-proof-v1\0");
    mac.update(ctx);
    mac.update(&[u8::from(host)]);
    Ok(mac)
}

pub(crate) async fn authenticate(
    io: &mut dyn AuthIo,
    store: &TrustStore,
    name: &str,
    binding: &[u8],
    key: &[u8],
    host_pairing: Option<&PairingControl>,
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
    ensure!(card.id() != remote.id(), "不能远程协助本机");
    ensure!(
        !store.peer(&remote.id())?.is_some_and(|p| p.revoked),
        "设备授权已撤销"
    );
    let ctx = if host {
        context(binding, &remote, &card, &remote_nonce, &our_nonce)?
    } else {
        context(binding, &card, &remote, &our_nonce, &remote_nonce)?
    };
    let permissions = Permissions::CONTROL.with_details(crate::device_trust::PermissionDetails {
        keyboard: true,
        mouse: true,
        ..Default::default()
    });
    let payload = proof(&ctx, host, host.then_some(permissions))?;
    let our_proof = Message::Proof {
        signature: store.sign(&payload),
    };
    let our_tag = Message::Confirm {
        tag: hex::encode(tag(key, &ctx, host)?.finalize().into_bytes()),
    };
    if !host {
        send(io, our_tag).await?;
        send(io, our_proof).await?;
        check_tag(receive(io).await?, tag(key, &ctx, true)?)?;
        let Message::Proof { signature } = receive(io).await? else {
            anyhow::bail!("缺少协助设备签名")
        };
        remote.verify(&proof(&ctx, true, Some(permissions))?, &signature)?;
    } else {
        check_tag(receive(io).await?, tag(key, &ctx, false)?)?;
        let Message::Proof { signature } = receive(io).await? else {
            anyhow::bail!("缺少协助设备签名")
        };
        remote.verify(&proof(&ctx, false, None)?, &signature)?;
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

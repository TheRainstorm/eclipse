use super::*;
use tokio::time::{sleep, timeout};
use webrtc::{
    turn::client::{Client, ClientConfig},
    util::Conn,
};

async fn client(addr: SocketAddr, credentials: &RTCIceServer) -> Result<Client> {
    let c = Client::new(ClientConfig {
        stun_serv_addr: addr.to_string(),
        turn_serv_addr: addr.to_string(),
        username: credentials.username.clone(),
        password: credentials.credential.clone(),
        realm: REALM.into(),
        software: String::new(),
        rto_in_ms: 20,
        conn: Arc::new(UdpSocket::bind(("127.0.0.1", 0)).await?),
        vnet: None,
    })
    .await?;
    c.listen().await?;
    Ok(c)
}

#[tokio::test]
async fn private_turn_relays_only_session_peers_and_revokes_live_allocations() -> Result<()> {
    let relay = Relay::start(Config {
        bind: "127.0.0.1:0".parse()?,
        public_ip: "127.0.0.1".parse()?,
        min_port: 38000,
        max_port: 38050,
    })
    .await?;
    let host = relay.issue("session-one", "host")?.remove(0);
    let viewer = relay.issue("session-one", "viewer")?.remove(0);
    let other = relay.issue("session-two", "host")?.remove(0);
    assert_ne!(host.username, viewer.username);
    let a = client(relay.local_addr(), &host).await?;
    let b = client(relay.local_addr(), &viewer).await?;
    let c = client(relay.local_addr(), &other).await?;
    let mapped = a.send_binding_request().await?;
    assert!(mapped.ip().is_loopback());
    let a_socket = a.allocate().await?;
    let b_socket = b.allocate().await?;
    let c_socket = c.allocate().await?;
    let (a_addr, b_addr, c_addr) = (
        a_socket.local_addr()?,
        b_socket.local_addr()?,
        c_socket.local_addr()?,
    );
    let mut buf = [0u8; 64];
    // Establish TURN peer permissions at both ends, then verify delivery.
    b_socket.send_to(b"prepare", a_addr).await?;
    a_socket.send_to(b"hello", b_addr).await?;
    let (n, src) = timeout(Duration::from_secs(2), b_socket.recv_from(&mut buf)).await??;
    assert_eq!(src, a_addr);
    assert_eq!(&buf[..n], b"hello");

    let private = UdpSocket::bind(("127.0.0.1", 0)).await?;
    a_socket
        .send_to(b"forbidden", private.local_addr()?)
        .await?;
    assert!(
        timeout(Duration::from_millis(100), private.recv_from(&mut buf))
            .await
            .is_err()
    );
    c_socket.send_to(b"prepare", a_addr).await?;
    a_socket.send_to(b"wrong session", c_addr).await?;
    assert!(
        timeout(Duration::from_millis(100), c_socket.recv_from(&mut buf))
            .await
            .is_err()
    );

    relay.revoke("session-one");
    relay.revoke("session-one");
    assert!(relay
        .auth
        .auth_handle(&host.username, REALM, mapped)
        .is_err());
    // The other session stays usable. Both revoked allocations disappear even
    // though neither original TURN client sent Refresh(0) or closed its socket.
    timeout(Duration::from_secs(3), async {
        loop {
            let infos = relay.server.get_allocations_info(None).await?;
            if infos.len() == 1 && infos.values().next().unwrap().username == other.username {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, turn::Error>(())
    })
    .await??;
    let stale = client(relay.local_addr(), &host).await?;
    assert!(timeout(Duration::from_secs(4), stale.allocate())
        .await?
        .is_err());
    a_socket.send_to(b"revoked", b_addr).await.ok();
    assert!(
        timeout(Duration::from_millis(100), b_socket.recv_from(&mut buf))
            .await
            .is_err()
    );
    relay.close().await?;
    let _restarted_listener = UdpSocket::bind(relay.local_addr()).await?;
    let _restarted_allocation = UdpSocket::bind(c_addr).await?;
    for c in [&a, &b, &c, &stale] {
        c.close().await?;
    }
    relay.close().await?;
    assert!(relay.issue("session-one", "host").is_err());
    Ok(())
}

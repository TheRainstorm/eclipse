use super::*;

#[tokio::test]
async fn test_local_interfaces() -> Result<()> {
    let vnet = Arc::new(Net::new(None));
    let interfaces = vnet.get_interfaces().await;
    let ips = local_interfaces(&vnet, &None, &None, &[NetworkType::Udp4, NetworkType::Udp6]).await;
    log::info!("interfaces: {:?}, ips: {:?}", interfaces, ips);
    Ok(())
}

#[tokio::test]
async fn candidate_sockets_do_not_overlap_wildcard_and_specific_binds() -> Result<()> {
    let net = Arc::new(Net::new(None));
    let specific = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = specific.local_addr().unwrap().port();
    let wildcard = SocketAddr::from(([0, 0, 0, 0], 0));
    assert!(listen_udp_in_port_range(&net, port, port, wildcard)
        .await
        .is_err());
    drop(specific);

    let wildcard = listen_udp_in_port_range(&net, port, port, wildcard).await?;
    let specific = SocketAddr::from(([127, 0, 0, 1], port));
    assert!(std::net::UdpSocket::bind(specific).is_err());
    drop(wildcard);
    assert!(std::net::UdpSocket::bind(specific).is_ok());
    Ok(())
}

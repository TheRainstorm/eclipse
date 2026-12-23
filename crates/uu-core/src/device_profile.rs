//! Resolve a saved device route once; every route shares device trust and the
//! existing media controller, without placing credentials in child arguments.
use crate::{
    device_book::{Destination, Launch, Store},
    device_trust::TrustStore,
    internet::{Provider, Settings},
    media::{FrameSender, MediaStats},
    Config,
};
use anyhow::{ensure, Context, Result};
use std::sync::Arc;
use tokio::sync::watch;

async fn cancelled(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow_and_update() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}
pub async fn view(
    launch: Launch,
    config: Config,
    frames: FrameSender,
    stats: Arc<MediaStats>,
    mut stop: watch::Receiver<bool>,
    input: Option<crate::native_input::NativeInputReceiver>,
) -> Result<()> {
    let store = TrustStore::open(config.at("device-trust"))?;
    let profiles = Store::open(config.at("device-trust"))?;
    let book = profiles.read()?;
    let name = book.sharing.name.clone();
    if let Ok(profile) = book.device(&launch.profile) {
        if !profile.forward_rules.is_empty()
            && !crate::port_forward::daemon::is_device_active(&launch.profile)
        {
            stats
                .port_forward
                .set_auto_start_rules(profile.forward_rules.clone());
        }
    }
    // The first connection may have pinned an identity after this window's
    // snapshot was created. Remember that pin for its subsequent reconnects.
    let expected = launch.expected_peer.clone().or_else(|| {
        book.device(&launch.profile)
            .ok()
            .and_then(|p| p.peer.clone())
    });
    let settings = match &launch.route.destination {
        Destination::Tailscale {mode,node,address} => {
            let connection = tokio::select! {
                (result, _) = async {
                    tokio::join!(
                        async {
                            let route = crate::tailscale::Authority::resolve(&config.state_dir,*mode,*address,Some(node)).await?;
                            crate::native_lan::connect_route(&route.target.to_string(),&store,&name,expected.as_deref(),
                                None,true,&stats.pairing,book.sharing.stream_udp_ports.ip,Some(&route)).await
                        },
                        crate::native_media::receive_codecs(&stats),
                    )
                } => result?,
                _=cancelled(&mut stop)=>return Ok(()),
            };
            profiles.bind(&launch.profile,&connection.peer.id())?;
            let media=connection.media.context("missing authenticated Tailscale media session")?;
            return media.view(frames,stats,stop,input).await;
        }
        Destination::Ip {
            address,
            legacy_device,
        } => {
            let legacy = legacy_device
                .as_ref()
                .map(|id| {
                    let book = crate::native_lan_store::Devices::open(
                        &config.at("native-lan/paired-devices.json"),
                    )?;
                    let device = book
                        .paired(id)
                        .context(uu_i18n::text("原有 IP 配对已经移除，请重新配对"))?
                        .clone();
                    Ok::<_, anyhow::Error>(device)
                })
                .transpose()?;
            let connection = tokio::select! {
                (result, _) = async {
                    tokio::join!(
                        crate::native_lan::connect_device_with_udp_range(address,&store,&name,expected.as_deref(),
                            legacy.as_ref(),true,&stats.pairing,book.sharing.stream_udp_ports.ip),
                        crate::native_media::receive_codecs(&stats),
                    )
                } => result?,
                _=cancelled(&mut stop)=>return Ok(()),
            };
            profiles.bind(&launch.profile,&connection.peer.id())?;
            let media=connection.media.context("missing authenticated IP WSS media session")?;
            return media.view(frames,stats,stop,input).await;
        }
        Destination::Plugin { plugin,device } => Settings {
            provider: Provider::Plugin(plugin.clone()),
            device: device.clone(),
            device_auth: true,
            expected_peer: expected.clone(),
            profile: Some(launch.profile.clone()),
            ..Default::default()
        },
        Destination::Vps { service, device } => {
            let server = launch
                .service
                .as_ref()
                .filter(|s| s.id == *service)
                .context(uu_i18n::text("缺少服务器配置快照"))?;
            Settings {
                provider: Provider::SelfHosted,
                server: server.address.clone(),
                device: device.clone(),
                insecure_skip_verify: server.insecure_skip_verify,
                server_token: server.token_file.clone(),
                server_ca: server.certificate.clone(),
                device_auth: true,
                expected_peer: expected.clone(),
                profile: Some(launch.profile.clone()),
                path_policy: launch.route.turn_path,
                ..Default::default()
            }
        }
        Destination::Community { contact } => {
            let peer = contact.device.id();
            ensure!(expected.as_ref().is_none_or(|id| id == &peer), "社区设备码与已配对的设备身份不一致");
            let seeds = crate::internet::community::configured_seeds(&config, &book.sharing.community_mesh)?;
            let connection = tokio::select! {
                result=crate::internet::community::join(contact, store.directory(), &seeds)=>result?,
                _=cancelled(&mut stop)=>return Ok(()),
            };
            let settings = Settings { expected_peer: Some(peer), profile: Some(launch.profile), ..Default::default() };
            return crate::device_internet::view_via(connection, &settings, &config, frames, stats,
                stop, input, crate::device_internet::ViewerEntrance::Community).await;
        }
        Destination::Assistance { .. } => anyhow::bail!("{}", uu_i18n::text("请从设备列表输入临时密码后发起远程协助。")),
        Destination::LegacyInternet { settings } => {
            ensure!(
                expected.is_none(),
                "{}", uu_i18n::format!("已升级公钥配对的设备不能降级使用旧共享密钥"));
            ensure!(
                std::fs::metadata(settings)?.len() <= 64 * 1024,
                "{}", uu_i18n::format!("旧连接配置过大"));
            serde_json::from_slice(&std::fs::read(settings)?)
                .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("旧连接配置格式错误，原文件已保留")))?
        }
        Destination::Unavailable(_)=>anyhow::bail!("{}",uu_i18n::text("请先安装并启用此连接方式的插件")),
    };
    crate::internet::view(settings, config, frames, stats, stop, input).await
}

/// Establish a headless port-forwarding tunnel to a saved, already-paired device
/// without creating a video/audio stream session.
pub async fn run_port_forward_tunnel(
    profile_id: &str,
    config: Config,
    client: Arc<crate::port_forward::Client>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let store = TrustStore::open(config.at("device-trust"))?;
    let profiles = Store::open(config.at("device-trust"))?;
    let book = profiles.read()?;
    let profile = book.device(profile_id)?.clone();
    let route = profile.route()?.clone();
    let name = book.sharing.name.clone();
    let expected = profile
        .peer
        .clone()
        .context(uu_i18n::text("后台端口转发仅支持已配对的设备"))?;
    ensure!(
        store.peer(&expected)?.is_some_and(|p| !p.revoked),
        "{}",
        uu_i18n::text("设备尚未完成配对，无法自动建立后台端口转发")
    );
    match &route.destination {
        Destination::Tailscale {
            mode,
            node,
            address,
        } => {
            let mut bootstrap = tokio::select! {
                result = async {
                    let resolved = crate::tailscale::Authority::resolve(
                        &config.state_dir,
                        *mode,
                        *address,
                        Some(node),
                    )
                    .await?;
                    crate::native_lan::connect_tunnel_route(
                        &resolved.target.to_string(),
                        &store,
                        &name,
                        Some(&expected),
                        None,
                        book.sharing.stream_udp_ports.ip,
                        Some(&resolved),
                    )
                    .await
                } => result?,
                _ = cancelled(&mut stop) => return Ok(()),
            };
            let result = bootstrap.run_port_forward(client, stop).await;
            bootstrap.close().await;
            result
        }
        Destination::Ip {
            address,
            legacy_device,
        } => {
            let legacy = legacy_device
                .as_ref()
                .map(|id| {
                    let book = crate::native_lan_store::Devices::open(
                        &config.at("native-lan/paired-devices.json"),
                    )?;
                    let device = book
                        .paired(id)
                        .context(uu_i18n::text("原有 IP 配对已经移除，请重新配对"))?
                        .clone();
                    Ok::<_, anyhow::Error>(device)
                })
                .transpose()?;
            let mut bootstrap = tokio::select! {
                result = crate::native_lan::connect_tunnel_route(
                    address,
                    &store,
                    &name,
                    Some(&expected),
                    legacy.as_ref(),
                    book.sharing.stream_udp_ports.ip,
                    None,
                ) => result?,
                _ = cancelled(&mut stop) => return Ok(()),
            };
            let result = bootstrap.run_port_forward(client, stop).await;
            bootstrap.close().await;
            result
        }
        Destination::Vps { service, device } => {
            let server = book
                .services
                .iter()
                .find(|s| s.id == *service)
                .context(uu_i18n::text("缺少服务器配置快照"))?;
            let settings = Settings {
                provider: Provider::SelfHosted,
                server: server.address.clone(),
                device: device.clone(),
                insecure_skip_verify: server.insecure_skip_verify,
                server_token: server.token_file.clone(),
                server_ca: server.certificate.clone(),
                device_auth: true,
                expected_peer: Some(expected),
                profile: Some(profile_id.to_owned()),
                path_policy: route.turn_path,
                ..Default::default()
            };
            let endpoint = settings.self_hosted()?;
            let mut connection = tokio::select! {
                result = crate::internet::self_hosted::join(&endpoint, &settings.device) => result?,
                _ = cancelled(&mut stop) => return Ok(()),
            };
            connection.ice = connection.ice.with_path(settings.path_policy)?;
            crate::device_internet::run_tunnel_via(connection, &settings, &config, client, stop)
                .await
        }
        Destination::Plugin { plugin, device } => {
            let settings = Settings {
                provider: Provider::Plugin(plugin.clone()),
                device: device.clone(),
                device_auth: true,
                expected_peer: Some(expected),
                profile: Some(profile_id.to_owned()),
                ..Default::default()
            };
            let provider = crate::plugins::registry().get(plugin)?;
            let mut connection = tokio::select! {
                result = provider.join(&config, device, false) => result?,
                _ = cancelled(&mut stop) => return Ok(()),
            };
            connection.ice = connection.ice.with_path(settings.path_policy)?;
            crate::device_internet::run_tunnel_via(connection, &settings, &config, client, stop)
                .await
        }
        Destination::Community { contact } => {
            let peer = contact.device.id();
            ensure!(expected == peer, "社区设备码与已配对的设备身份不一致");
            let seeds = crate::internet::community::configured_seeds(
                &config,
                &book.sharing.community_mesh,
            )?;
            let connection = tokio::select! {
                result = crate::internet::community::join(contact, store.directory(), &seeds) => result?,
                _ = cancelled(&mut stop) => return Ok(()),
            };
            let settings = Settings {
                expected_peer: Some(peer),
                profile: Some(profile_id.to_owned()),
                ..Default::default()
            };
            crate::device_internet::run_tunnel_via(connection, &settings, &config, client, stop)
                .await
        }
        Destination::Assistance { .. }
        | Destination::LegacyInternet { .. }
        | Destination::Unavailable(_) => {
            anyhow::bail!("{}", uu_i18n::text("该连接方式暂不支持后台自动端口转发"))
        }
    }
}

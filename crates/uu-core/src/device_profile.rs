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
        if !profile.forward_rules.is_empty() {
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

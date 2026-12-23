//! Public-key device sessions above UU/self-hosted rendezvous. No shared key
//! file is required. A provisional data-only peer cannot read the desktop.
use crate::{
    config::Config,
    device_auth, device_book,
    device_channel::Bootstrap,
    internet::{self, Connection, Provider, Settings},
    media::{FrameSender, MediaStats},
    native::{self, HostStatus, SharingConfig},
    shared_host::Access,
};
use anyhow::{ensure, Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

// Bound provisional peers without counting authenticated media sessions.
const MAX_PENDING_DEVICE_AUTH: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", content = "message", rename_all = "snake_case")]
pub enum EndpointStatus {
    Starting,
    Ready,
    Authenticating,
    Streaming,
    Error(String),
    Stopped,
}
impl EndpointStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Starting => uu_i18n::text("正在连接服务…").into(),
            Self::Ready => uu_i18n::text("可连接").into(),
            Self::Authenticating => uu_i18n::text("正在验证设备…").into(),
            Self::Streaming => uu_i18n::text("正在串流").into(),
            Self::Error(e) => e.clone(),
            Self::Stopped => uu_i18n::text("已停止").into(),
        }
    }
}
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

pub(crate) async fn view(
    connection: Connection,
    settings: &Settings,
    config: &Config,
    frames: FrameSender,
    stats: Arc<MediaStats>,
    stop: watch::Receiver<bool>,
    input: Option<crate::native_input::NativeInputReceiver>,
) -> Result<()> {
    let label = match &settings.provider {
        Provider::Plugin(id) => crate::plugins::registry().get(id)?.descriptor().name,
        Provider::SelfHosted => uu_i18n::text("TURN服务器"),
    };
    view_via(connection, settings, config, frames, stats, stop, input, ViewerEntrance::Internet(label)).await
}

pub(crate) enum ViewerEntrance { Internet(&'static str), Community }

pub(crate) async fn view_via(
    mut connection: Connection,
    settings: &Settings,
    config: &Config,
    frames: FrameSender,
    stats: Arc<MediaStats>,
    mut stop: watch::Receiver<bool>,
    input: Option<crate::native_input::NativeInputReceiver>,
    entrance: ViewerEntrance,
) -> Result<()> {
    let store = crate::device_trust::TrustStore::open(config.at("device-trust"))?;
    let book = device_book::Store::open(config.at("device-trust"))?;
    let sharing = book.read()?.sharing;
    let name = sharing.name;
    if matches!(entrance, ViewerEntrance::Internet(_)) && matches!(settings.provider, Provider::SelfHosted) {
        connection.ice = connection.ice.with_udp_range(sharing.stream_udp_ports.account_range());
    }
    let assistance = connection.transport.assistance_key().map(|key| zeroize::Zeroizing::new(key.to_vec()));
    let is_assistance = assistance.is_some();
    let ice = connection.ice.clone();
    stats.connection.set_service(match entrance {
        ViewerEntrance::Internet(label) => label,
        ViewerEntrance::Community => uu_i18n::text("社区网络"),
    });
    let mut bootstrap = tokio::select! {
        (result, _) = async {
            tokio::join!(
                Bootstrap::viewer(connection),
                crate::native_media::receive_codecs(&stats),
            )
        } => match result {
            Err(error) if matches!(entrance, ViewerEntrance::Community) => return Err(error.context(uu_i18n::text(
                "社区节点已通知对方，但设备间直连未建立。若网络限制直连，可使用自己的 TURN 服务器。"))),
            result => result?,
        },
        _=cancelled(&mut stop)=>return Ok(()),
    };
    let result = async {
        let authentication = async {
            match assistance {
                Some(key) => device_auth::assistance::authenticate(&mut bootstrap.io, &store, &name, &bootstrap.binding, &key,
                    None, settings.expected_peer.as_deref()).await,
                None => device_auth::client(&mut bootstrap.io, &store, &name, &bootstrap.binding,
                    settings.expected_peer.as_deref(), false, &stats.pairing).await,
            }
        };
        let remote=tokio::select! {result=authentication=>result?,_=cancelled(&mut stop)=>return Ok(())};
        if let Some(profile) = settings.profile.as_ref().filter(|_| !is_assistance) {
            book.bind(profile, &remote.device.id())?;
        }
        tokio::select! {result=bootstrap.ready(false)=>result?,_=cancelled(&mut stop)=>return Ok(())};
        stats.native_progress.authenticated_host(remote.device);
        native::view_direct(&mut bootstrap, &ice, frames, stats.clone(), stop, input).await
    }
    .await;
    bootstrap.close().await;
    result
}

pub(crate) async fn run_tunnel_via(
    mut connection: Connection,
    settings: &Settings,
    config: &Config,
    client: Arc<crate::port_forward::Client>,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    let store = crate::device_trust::TrustStore::open(config.at("device-trust"))?;
    let book = device_book::Store::open(config.at("device-trust"))?;
    let sharing = book.read()?.sharing;
    let name = sharing.name;
    if matches!(settings.provider, Provider::SelfHosted) {
        connection.ice = connection
            .ice
            .with_udp_range(sharing.stream_udp_ports.account_range());
    }
    let expected = settings
        .expected_peer
        .as_deref()
        .context(uu_i18n::text("后台端口转发仅支持已配对的设备"))?;
    ensure!(
        store.peer(expected)?.is_some_and(|p| !p.revoked),
        "{}",
        uu_i18n::text("设备尚未完成配对，无法自动建立后台端口转发")
    );
    let mut bootstrap = tokio::select! {
        result = Bootstrap::viewer_with_tunnel(connection, true) => result?,
        _ = cancelled(&mut stop) => return Ok(()),
    };
    let display = crate::device_auth::PairingDisplay::default();
    let result = async {
        let _remote = tokio::select! {
            result = device_auth::client(
                &mut bootstrap.io,
                &store,
                &name,
                &bootstrap.binding,
                Some(expected),
                false,
                &display,
            ) => result?,
            _ = cancelled(&mut stop) => return Ok(()),
        };
        bootstrap.run_port_forward(client, stop).await
    }
    .await;
    bootstrap.close().await;
    result
}

pub async fn serve_connection(
    connection: Connection,
    sharing: SharingConfig,
    access: &Access,
    stop: watch::Receiver<bool>,
    status: Option<watch::Sender<HostStatus>>,
    clipboard: Option<crate::native_lan::ClipboardFactory>,
) -> Result<native::HostReport> {
    serve_connection_with_permit(connection, sharing, access, stop, status, clipboard, None).await
}

pub(crate) async fn serve_connection_with_permit(
    connection: Connection,
    sharing: SharingConfig,
    access: &Access,
    stop: watch::Receiver<bool>,
    status: Option<watch::Sender<HostStatus>>,
    clipboard: Option<crate::native_lan::ClipboardFactory>,
    pending_authentication: Option<OwnedSemaphorePermit>,
) -> Result<native::HostReport> {
    serve_authenticated_connection(connection,sharing,access,stop,status,clipboard,pending_authentication,None).await
}
pub(crate) async fn serve_ip_connection(
    connection:Connection,sharing:SharingConfig,access:&Access,stop:watch::Receiver<bool>,
    status:Option<watch::Sender<HostStatus>>,clipboard:Option<crate::native_lan::ClipboardFactory>,
    permit:OwnedSemaphorePermit,admitted:tokio::sync::oneshot::Sender<String>,
)->Result<native::HostReport>{
    serve_authenticated_connection(connection,sharing,access,stop,status,clipboard,Some(permit),Some(admitted)).await
}
async fn serve_authenticated_connection(
    mut connection:Connection,mut sharing:SharingConfig,access:&Access,mut stop:watch::Receiver<bool>,
    status:Option<watch::Sender<HostStatus>>,clipboard:Option<crate::native_lan::ClipboardFactory>,
    pending_authentication:Option<OwnedSemaphorePermit>,admitted:Option<tokio::sync::oneshot::Sender<String>>,
)->Result<native::HostReport>{
    let first = tokio::select! {
        result=tokio::time::timeout(Duration::from_secs(20), connection.transport.receive())=>result.context("initial device signaling timed out")??,
        _=cancelled(&mut stop)=>{connection.transport.close().await;return Ok(native::HostReport::default());},
    };
    ensure!(
        crate::device_channel::is_bootstrap(&first),
        "{}", uu_i18n::format!("控制端仍使用旧配对文件协议，请升级并通过短码完成设备配对"));
    if first["payload"]["direct_only"] == true {
        connection.ice = connection.ice.with_path(crate::internet::PathPolicy::DirectOnly)?;
    }
    let tunnel_only = first["payload"]["tunnel_only"] == true;
    let browser = connection.transport.browser_grant().map(|grant| {
        (grant.viewer.to_owned(), zeroize::Zeroizing::new(grant.key.to_vec()), grant.profile.cloned())
    });
    let browser_share = browser.as_ref().map(|(_, _, profile)| profile.clone().unwrap_or_default());
    let assistance = connection.transport.assistance_key().map(|key| zeroize::Zeroizing::new(key.to_vec()));
    let ice = connection.ice.clone();
    let mut bootstrap = tokio::select! {
        result=Bootstrap::host(connection,first)=>result?,
        _=cancelled(&mut stop)=>return Ok(native::HostReport::default()),
    };
    let result = async {
        let authentication = async {
            if let Some((id,key,profile))=browser {
                return device_auth::assistance::browser_link(&mut bootstrap.io,&access.store,&access.name,
                    &bootstrap.binding,&key,&id,&access.pairing,profile.as_ref()).await;
            }
            match assistance {
                Some(key) => device_auth::assistance::authenticate(&mut bootstrap.io, &access.store, &access.name,
                    &bootstrap.binding, &key, Some(&access.pairing), None).await,
                None => device_auth::host_with_policy(&mut bootstrap.io, &access.store, &access.name, &bootstrap.binding,
                    &access.pairing, ice.ip_route.is_some_and(|r| r.cleartext)).await,
            }
        };
        let mut authorized=tokio::select! {result=authentication=>result?,_=cancelled(&mut stop)=>return Ok(native::HostReport::default())};
        // A successful device proof leaves the bounded provisional population.
        // The session lease below owns media/revocation through full cleanup.
        let peer = authorized.device.id();
        if ice.ip_route.is_some_and(|r|r.pair_only) {
            use crate::device_auth::AuthIo;
            AuthIo::send(&mut bootstrap.io,serde_json::json!({"stage":"paired"})).await?;
            let ack=tokio::time::timeout(Duration::from_secs(5),AuthIo::receive(&mut bootstrap.io)).await??;
            ensure!(ack==serde_json::json!({"stage":"paired-ack"}),"invalid IP pairing receipt");
            return Ok(native::HostReport::default());
        }
        if tunnel_only {
            drop(pending_authentication);
            let allowed = authorized.temporary.is_none()
                && authorized.permissions.details().port_forward
                && access
                    .store
                    .peer(&peer)?
                    .is_some_and(|p| !p.revoked && p.inbound.is_some());
            if !allowed {
                bootstrap
                    .reject_tunnel(uu_i18n::text("当前设备未被授予端口转发权限"))
                    .await;
                return Ok(native::HostReport::default());
            }
            let (tunnel_stop_tx, tunnel_stop_rx) = watch::channel(false);
            let watch_access = access.clone();
            let watch_peer = peer.clone();
            let mut app_stop = stop.clone();
            let guard_task = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(500));
                loop {
                    if *app_stop.borrow() {
                        break;
                    }
                    tokio::select! {
                        _ = app_stop.changed() => break,
                        _ = tick.tick() => {
                            let still_ok = watch_access
                                .store
                                .peer(&watch_peer)
                                .ok()
                                .flatten()
                                .is_some_and(|p| {
                                    !p.revoked
                                        && p.inbound.is_some_and(|perm| perm.details().port_forward)
                                });
                            if !still_ok {
                                break;
                            }
                        }
                    }
                }
                tunnel_stop_tx.send_replace(true);
            });
            let served = bootstrap.serve_port_forward(tunnel_stop_rx).await;
            guard_task.abort();
            served?;
            return Ok(native::HostReport::default());
        }
        drop(pending_authentication);
        let defaults=access.sessions.administration.lock().unwrap().as_ref().map(|admin|admin.defaults());
        if let Some(defaults)=&defaults {sharing=defaults.native();}
        if let Some(profile) = &browser_share {
            if let Err(error) = profile.apply(&mut sharing) {
                bootstrap.reject_media().await;
                return Err(error);
            }
        }
        let lease=match access.claim_authenticated(&mut authorized) {Ok(lease)=>lease,Err(error)=>{bootstrap.reject_media().await;return Err(error);}};
        if let Some(route)=ice.ip_route{
            let source = if ice.tailnet.is_some() { crate::connection_history::Source::Tailscale }
                else { crate::connection_history::Source::Ip };
            lease.source(source,Some(route.peer));
        }
        else{lease.source(crate::connection_history::Source::Internet,None);}
        if let Some(admitted)=admitted{let _=admitted.send(peer.clone());}
        let cancellation = access.cancellation(&lease, &peer, Some(authorized.permissions), stop);
        sharing.allow_input &= authorized.permissions.control;
        sharing.session=Some(crate::shared_host::SessionContext{access:Arc::new(access.clone()),peer:peer.clone(),
            permissions:authorized.permissions,session_id:Some(lease.id().to_owned()),browser_share});
        let clipboard=if authorized.permissions.details().clipboard && defaults.as_ref().is_none_or(|settings|settings.clipboard) {clipboard}else{None};
        if let Some(factory) = clipboard {
            match factory(lease.id()) {
                Ok(state) => sharing.clipboard = Some(state),
                Err(error) => { bootstrap.reject_media().await; return Err(error); }
            }
        }
        // The media owner takes the backend only after this final send succeeds.
        let mut pending_clipboard = native::ClipboardLifetime(sharing.clipboard.take());
        bootstrap.ready(true).await?;
        sharing.clipboard = pending_clipboard.0.take();
        let (progress,mut observe)=watch::channel(HostStatus::Starting);
        let mut disconnected=bootstrap.closed_signal();
        let serving = native::serve_direct_with_authority(
            &mut bootstrap, &ice, sharing, cancellation.receiver.clone(), Some(progress), access.sessions.input.clone(),
        );
        tokio::pin!(serving);
        let mut observing=true;
        let mut watching_connection=true;
        let result=loop {tokio::select! {
            result=&mut serving=>break result,
            _=cancelled(&mut disconnected),if watching_connection=>{watching_connection=false;lease.cancel();},
            changed=observe.changed(),if observing=>{
                if changed.is_err(){observing=false;}else{
                    let phase=observe.borrow_and_update().clone();lease.progress(phase.clone());
                    if let Some(status)=&status {status.send_replace(phase);}
                }
            }
        }};
        lease.finish(result.is_ok());
        drop(cancellation);
        drop(lease);
        result
    }
    .await;
    bootstrap.close().await;
    result
}

/// Keep each configured endpoint published across stream disconnects. The
/// access context and capture defaults are shared with the IP listener.
pub async fn listen(
    settings: Settings,
    config: Config,
    sharing: SharingConfig,
    access: Arc<Access>,
    stop: watch::Receiver<bool>,
    status: watch::Sender<EndpointStatus>,
    stream_status: watch::Sender<HostStatus>,
    clipboard: Option<crate::native_lan::ClipboardFactory>,
) {
    listen_with_updates(settings, config, sharing, access, stop, status, stream_status, clipboard, EntranceUpdates::default()).await;
}

pub(crate) async fn listen_with_updates(
    settings: Settings, config: Config, sharing: SharingConfig, access: Arc<Access>,
    stop: watch::Receiver<bool>, status: watch::Sender<EndpointStatus>,
    stream_status: watch::Sender<HostStatus>, clipboard: Option<crate::native_lan::ClipboardFactory>,
    updates: EntranceUpdates,
) {
    listen_concurrent(Entrance::Internet(settings), config, sharing, access, stop, status, stream_status, clipboard, updates).await;
}

pub(crate) async fn listen_community_mesh(
    seeds: Vec<internet::community::mesh::Point>, config: Config, sharing: SharingConfig, access: Arc<Access>,
    stop: watch::Receiver<bool>, status: watch::Sender<EndpointStatus>, stream_status: watch::Sender<HostStatus>,
    clipboard: Option<crate::native_lan::ClipboardFactory>,
) {
    listen_concurrent(Entrance::CommunityMesh(seeds), config, sharing, access, stop, status, stream_status, clipboard, EntranceUpdates::default()).await;
}

enum Entrance { Internet(Settings), CommunityMesh(Vec<internet::community::mesh::Point>) }
enum Listener {
    Plugin(Box<dyn crate::plugins::Listener>),
    SelfHosted(internet::self_hosted::Listener),
    Community(internet::community::Listener),
}
impl Listener {
    async fn online(entrance: &Entrance, config: &Config, access: &Access, verification: Option<bool>) -> Result<Self> {
        let settings = match entrance {
            Entrance::Internet(settings) => settings,
            Entrance::CommunityMesh(manual) => {
                let seeds = internet::community::configured_seeds(config, manual)?;
                return Ok(Self::Community(internet::community::Listener::online_mesh(&seeds, access.store.clone()).await?));
            }
        };
        match &settings.provider {
            Provider::Plugin(id)=>Ok(Self::Plugin(crate::plugins::registry().get(id)?.listen(config,settings.development_relay).await?)),
            Provider::SelfHosted=>{
                let mut endpoint = settings.self_hosted()?;
                if let Some(skip) = verification {
                    endpoint.insecure_skip_verify = skip;
                }
                Ok(Self::SelfHosted(internet::self_hosted::Listener::online_for_host(
                    &endpoint, &settings.device, &access.name, Some(access.pairing.clone()),
                ).await?))
            },
        }
    }
    fn availability(&self) -> Option<watch::Receiver<bool>> {
        match self { Self::Community(listener) => Some(listener.availability()), _ => None }
    }
    async fn accept(&mut self) -> Result<crate::plugins::Incoming> {
        match self {
            Self::Plugin(listener) => listener.accept_session().await,
            Self::SelfHosted(listener) => listener.accept().await.map(crate::plugins::Incoming::Native),
            Self::Community(listener) => listener.accept().await.map(crate::plugins::Incoming::Native),
        }
    }
    async fn close(&mut self) {
        match self {
            Self::Plugin(listener) => listener.close().await,
            Self::SelfHosted(listener) => listener.close().await,
            Self::Community(listener) => listener.close().await,
        }
    }
}

#[derive(Default)]
pub(crate) struct EntranceUpdates {
    pub account: Option<(device_book::Store, watch::Sender<device_book::Service>)>,
    pub verification: Option<watch::Receiver<bool>>,
    pub reconnect: Option<watch::Receiver<u64>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EntranceGeneration {
    verification: Option<bool>,
    reconnect: Option<u64>,
}

async fn watch_changed<T>(receiver: Option<&mut watch::Receiver<T>>) {
    if let Some(receiver) = receiver {
        if receiver.changed().await.is_ok() { return; }
    }
    std::future::pending::<()>().await;
}

impl EntranceUpdates {
    // A new login rotates the token file without changing the server ID or WSS URL.
    // Re-open the owner's book only after the previous generation has drained.
    async fn reload_account(
        store: device_book::Store,
        current: watch::Sender<device_book::Service>,
        settings: &mut Settings,
    ) -> Result<()> {
        let id = current.borrow().id.clone();
        let latest = tokio::task::spawn_blocking(move || -> Result<_> {
            Ok(store.read()?.service(&id)?.clone())
        }).await??;
        ensure!(latest.host_enabled && latest.address == settings.server,
            "{}", uu_i18n::text("该 TURN 入口已停止或已更改，请刷新后重试。"));
        settings.device = latest.published_name.clone();
        settings.server_token = latest.token_file.clone();
        settings.server_ca = latest.certificate.clone();
        current.send_replace(latest);
        Ok(())
    }

    fn begin(&mut self) -> EntranceGeneration {
        EntranceGeneration {
            verification: self.verification.as_mut().map(|rx| *rx.borrow_and_update()),
            reconnect: self.reconnect.as_mut().map(|rx| *rx.borrow_and_update()),
        }
    }

    fn pending(&self, active: EntranceGeneration) -> bool {
        let current = EntranceGeneration {
            verification: self.verification.as_ref().map(|rx| *rx.borrow()),
            reconnect: self.reconnect.as_ref().map(|rx| *rx.borrow()),
        };
        current != active
    }

    async fn changed(&mut self) {
        tokio::select! {
            _ = watch_changed(self.verification.as_mut()) => {},
            _ = watch_changed(self.reconnect.as_mut()) => {},
        }
    }
}

#[cfg(test)]
mod entrance_generation_tests {
    use super::*;

    #[tokio::test]
    async fn account_reconnect_refreshes_the_selected_login_and_fails_closed_on_replacement() {
        use crate::internet::enrollment::{self, Enrollment, ExistingService};
        let dir = tempfile::tempdir().unwrap();
        let store = device_book::Store::open(dir.path()).unwrap();
        let mut invite = Enrollment::new("first".into(),
            format!("wss://signal.example/v1/signal?account={}", "11".repeat(32)),
            zeroize::Zeroizing::new("ab".repeat(32)), None).unwrap();
        let initial = enrollment::import(dir.path(), &invite, true).unwrap();
        let (tx, rx) = watch::channel(initial.clone());
        let mut settings = Settings { server: initial.address.clone(), server_token: initial.token_file.clone(),
            ..Default::default() };
        invite.name = "next".into();
        invite.token = zeroize::Zeroizing::new("dc".repeat(32));
        let changed = enrollment::replace(dir.path(), &invite, &ExistingService {
            address: initial.address.clone(), name: initial.name.clone()
        }).unwrap();
        assert_ne!(initial.token_file, changed.token_file);
        EntranceUpdates::reload_account(store.clone(), tx.clone(), &mut settings).await.unwrap();
        assert_eq!(settings.server_token, changed.token_file);
        assert_eq!(rx.borrow().name, "next");
        store.edit(|b| { b.services[0].host_enabled = false; Ok(()) }).unwrap();
        assert!(EntranceUpdates::reload_account(store.clone(), tx.clone(), &mut settings).await.is_err());
        store.edit(|b| { b.services[0].host_enabled = true; b.services[0].address = invite.url.replace("signal.example", "new.example"); Ok(()) }).unwrap();
        assert!(EntranceUpdates::reload_account(store, tx, &mut settings).await.is_err());
    }

    #[tokio::test]
    async fn manual_account_reconnect_coalesces_and_does_not_change_tls() {
        let (tls, verification) = watch::channel(false);
        let (request, reconnect) = watch::channel(0);
        let mut updates = EntranceUpdates { account: None, verification: Some(verification), reconnect: Some(reconnect) };
        let before = updates.begin();
        assert!(!updates.pending(before));
        tls.send_replace(true);
        assert!(updates.pending(before));
        tls.send_replace(false);
        assert!(!updates.pending(before), "undoing a TLS choice does not retire the entrance");
        request.send_replace(1);
        request.send_replace(2);
        tokio::time::timeout(Duration::from_secs(1), updates.changed()).await.unwrap();
        assert!(updates.pending(before), "a watched wake does not acknowledge a generation");
        let after = updates.begin();
        assert_eq!(after.verification, before.verification);
        assert_eq!(after.reconnect, Some(2));
        assert!(!updates.pending(after));
    }
}

async fn listen_concurrent(mut entrance: Entrance, config: Config, sharing: SharingConfig, access: Arc<Access>, mut stop: watch::Receiver<bool>,
    status: watch::Sender<EndpointStatus>, stream_status: watch::Sender<HostStatus>, clipboard: Option<crate::native_lan::ClipboardFactory>,
    mut entrance_updates: EntranceUpdates) {
    let account_udp = if matches!(&entrance, Entrance::Internet(Settings { provider: Provider::SelfHosted, .. })) {
        let active = access.sessions.administration.lock().unwrap().as_ref()
            .map(|admin| admin.defaults().stream_udp_ports.account_range());
        match active.map_or_else(|| internet::account_udp_range(&config), Ok) {
            Ok(range) => Some(range),
            Err(error) => {
                status.send_replace(EndpointStatus::Error(format!("{error:#}")));
                return;
            }
        }
    } else {
        None
    };
    while !*stop.borrow() {
        status.send_replace(EndpointStatus::Starting);
        let active = entrance_updates.begin();
        let account = entrance_updates.account.clone();
        let opening = async {
            if let (Some((store, current)), Entrance::Internet(settings)) = (account, &mut entrance) {
                EntranceUpdates::reload_account(store, current, settings).await?;
            }
            tokio::time::timeout(Duration::from_secs(20), Listener::online(&entrance, &config, &access, active.verification))
                .await.context(uu_i18n::text("连接服务上线超时"))?
        };
        let opened=tokio::select! {
            result=opening=>result,
            _=cancelled(&mut stop)=>break,
            _=entrance_updates.changed()=>continue,
        };
        let mut listener=match opened {
            Ok(listener)=>listener,
            Err(error)=>{status.send_replace(EndpointStatus::Error(format!("{error:#}")));tokio::select!{_=cancelled(&mut stop)=>break,_=tokio::time::sleep(Duration::from_secs(3))=>{},_=entrance_updates.changed()=>{}}continue;}
        };
        let mut availability = listener.availability();
        status.send_replace(if availability.as_ref().is_none_or(|health| *health.borrow()) {
            EndpointStatus::Ready
        } else { EndpointStatus::Starting });
        let mut sessions=tokio::task::JoinSet::new();
        let pending_authentication=Arc::new(Semaphore::new(MAX_PENDING_DEVICE_AUTH));
        let mut draining = false;
        loop {
            // A host's long-lived WSS transport owns the already admitted
            // sessions. Retire this entrance only after they finish; never
            // admit a new session through a generation scheduled to retire.
            let changed = entrance_updates.pending(active);
            if changed && sessions.is_empty() { break; }
            if changed != draining {
                draining = changed;
                status.send_replace(if changed { EndpointStatus::Starting } else { EndpointStatus::Ready });
            }
            tokio::select! {
                _=cancelled(&mut stop)=>break,
                _=entrance_updates.changed()=>{},
                ready=async {
                    let health = availability.as_mut().unwrap();
                    health.changed().await.ok().map(|_| *health.borrow_and_update())
                }, if availability.is_some() => {
                    let Some(ready) = ready else { break; };
                    status.send_replace(if ready { EndpointStatus::Ready } else {
                        EndpointStatus::Error(uu_i18n::text("社区节点暂时离线，正在重新登记").into())
                    });
                }
                result=sessions.join_next(),if !sessions.is_empty()=>{
                    if let Some(Ok(Err(error)))=result {tracing::warn!(%error,"native internet viewer ended");}
                },
                connection=listener.accept()=>{
                    let connection=match connection {Ok(connection)=>connection,Err(error)=>{status.send_replace(EndpointStatus::Error(format!("{error:#}")));break;}};
                    if entrance_updates.pending(active) {
                        if let crate::plugins::Incoming::Native(mut connection)=connection {
                            connection.transport.close().await;
                        }
                        continue;
                    }
                    let pending=if let crate::plugins::Incoming::Native(_)=&connection {
                        match pending_authentication.clone().try_acquire_owned() {
                            Ok(permit)=>Some(permit),
                            Err(_)=>{
                                if let crate::plugins::Incoming::Native(mut connection)=connection {connection.transport.close().await;}
                                continue;
                            },
                        }
                    }else{
                        // An independent protocol provider owns authorization
                        // before handing its session to the engine.
                        None
                    };
                    let access=access.clone();
                    let defaults=access.sessions.administration.lock().unwrap().as_ref().map(|admin|admin.defaults());
                    let sharing=defaults.as_ref().map_or_else(||sharing.clone(),|s|s.native());
                    let stop=stop.clone();let clipboard=clipboard.clone();let progress=stream_status.clone();
                    sessions.spawn(async move {
                        let crate::plugins::Incoming::Native(mut connection)=connection else {
                            if let crate::plugins::Incoming::Protocol(session)=connection {
                                let clipboard=if defaults.as_ref().is_none_or(|s|s.clipboard){clipboard}else{None};
                                return session.serve(crate::plugins::HostContext {sharing,sessions:access.sessions.clone(),stop,progress,clipboard}).await;
                            }
                            unreachable!()
                        };
                        if let Some(range) = account_udp {
                            connection.ice = connection.ice.with_udp_range(range);
                        }
                        let (phase,mut updates)=watch::channel(HostStatus::Starting);
                        let serving=serve_connection_with_permit(connection,sharing,&access,stop,Some(phase),clipboard,pending);
                        tokio::pin!(serving);
                        let mut observing=true;
                        loop {tokio::select! {
                            result=&mut serving=>return result,
                            result=updates.changed(),if observing=>{if result.is_err(){observing=false;}else{progress.send_replace(updates.borrow_and_update().clone());}}
                        }}
                    });
                },
            }
        }
        listener.close().await;
        let draining=async {while sessions.join_next().await.is_some(){}};
        if tokio::time::timeout(Duration::from_secs(5),draining).await.is_err(){sessions.abort_all();while sessions.join_next().await.is_some(){}}
        if !*stop.borrow(){tokio::time::sleep(Duration::from_millis(200)).await;}
    }
    status.send_replace(EndpointStatus::Stopped);
}

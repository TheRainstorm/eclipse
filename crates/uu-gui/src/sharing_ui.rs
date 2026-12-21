//! One host owner for IP, installed connection services and VPS. The GUI owns all human decisions and OS
//! clipboard initialization; listeners share capture defaults and authorization.
use eframe::egui;
use std::{
    sync::{atomic::Ordering, mpsc, Arc},
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::{mpsc as async_mpsc, watch};
use uu_core::{
    device_auth::{PairApproval, PairRequest, PairStatus},
    device_book::Book,
    device_internet::EndpointStatus,
    device_trust::{InputPermissions, Permissions, TrustStore},
    native::HostStatus,
    native_lan as lan,
    shared_host::Access,
};

enum Event {
    Listening(lan::Handle),
    Legacy(lan::Event),
    Clipboard(Arc<uu_core::clipboard::Clipboard>),
    Notice(String),
    Ended,
    Restart,
}

pub(super) fn permissions(ui:&mut egui::Ui,value:&mut Permissions)->bool {
    let mut details=value.details();
    let mut changed=false;
    changed|=crate::theme::switch(ui,&mut details.keyboard,uu_i18n::text("键盘")).changed();
    changed|=crate::theme::switch(ui,&mut details.mouse,uu_i18n::text("鼠标")).changed();
    changed|=crate::theme::switch(ui,&mut details.gamepad,uu_i18n::text("手柄")).changed();
    changed|=crate::theme::switch(ui,&mut details.clipboard,uu_i18n::text("剪贴板")).changed();
    changed|=crate::theme::switch(ui,&mut details.manage_server,uu_i18n::text("管理服务和连接权限")).changed();
    if changed {*value=value.with_details(details);}
    changed
}

pub(super) fn input_permissions(ui:&mut egui::Ui,value:&mut InputPermissions,max:InputPermissions)->bool {
    let mut changed=false;
    for (enabled,label,field) in [
        (max.keyboard,uu_i18n::text("键盘"),&mut value.keyboard),
        (max.mouse,uu_i18n::text("鼠标"),&mut value.mouse),
        (max.gamepad,uu_i18n::text("手柄"),&mut value.gamepad),
    ] {
        let response=ui.add_enabled_ui(enabled,|ui|crate::theme::switch(ui,field,label)).inner;
        changed|=response.changed();
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_pin_prompt_is_centered_and_reject_advances_to_the_next_request() {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(560.0, 350.0));
        let mut host = host_ui();
        let mut replies: Vec<_> = ["Fixture first", "Fixture second"].into_iter().map(|name| {
            let (respond, reply) = tokio::sync::oneshot::channel();
            let (_state, status) = watch::channel(PairStatus::Waiting);
            host.pending.push(Pending {
                id: name.into(), name: name.into(), respond: Some(respond), status,
                code: Default::default(), control: true, manage: None, temporary: false,
            });
            reply
        }).collect();
        let mut frame = |events, first| {
            ctx.run(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| { ui.label("Unrelated launcher page"); });
                assert_eq!(host.dialogs(ctx), first);
            })
        };
        let _ = frame(vec![], true);
        let output = frame(vec![], false);
        let label = |value: &str| output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if text.galley.text() == value => Some(text.pos + text.galley.rect.center().to_vec2()),
            _ => None,
        });
        let prompt = label(&uu_i18n::format!("{} 希望连接本机", "Fixture first")).unwrap();
        assert!(screen.contains(prompt) && (prompt.x - screen.center().x).abs() < 150.0);
        assert!(label(&uu_i18n::format!("{} 希望连接本机", "Fixture second")).is_none());
        let reject = label(uu_i18n::text("拒绝")).unwrap();
        let button = |pressed| egui::Event::PointerButton {
            pos: reject, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
        };
        let _ = frame(vec![egui::Event::PointerMoved(reject), button(true)], false);
        let _ = frame(vec![button(false)], false);
        assert!(matches!(replies[0].try_recv(), Ok(None)));
        let _ = frame(vec![], true);
        assert!(matches!(replies[1].try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
    }

    fn host_ui() -> HostUi {
        HostUi::with_startup(|_| Ok(None))
    }
    fn poll_until(host: &mut HostUi, ctx: &egui::Context, condition: impl Fn(&HostUi) -> bool) {
        let start = std::time::Instant::now();
        while !condition(host) {
            host.poll(ctx, 0);
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "host transition timed out: {:?}",
                host.statuses()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    fn disabled_ip_never_binds_or_creates_legacy_listener_state() {
        let root=std::env::temp_dir().join(format!("eclipse-host-no-ip-{}",uuid::Uuid::new_v4()));
        let config=uu_core::Config{data_dir:root.join("data"),state_dir:root.join("state"),signaling_host:"unreachable.example.invalid".into()};
        let trust=TrustStore::open(config.at("device-trust")).unwrap();
        let ctx=egui::Context::default();
        let mut host=host_ui();
        let mut book=Book::default();book.sharing.ip_enabled=false;
        assert!(host.start(config.clone(),book.clone(),trust.clone(),&ctx).unwrap_err().to_string().contains("至少一个"));
        book.sharing.plugin_services=vec!["example-addon".into()];
        assert!(host.start(config.clone(),book,trust,&ctx).unwrap_err().to_string().contains("至少一个"));
        assert!(!host.uses_provider("example-addon"));
        assert!(host.statuses().iter().all(|(n,_)|n!="IP 直连"));
        assert!(!config.at("native-lan").exists(),"disabled IP must never initialize legacy listener identity or keys");
        host.stop();poll_until(&mut host,&ctx,|h|!h.running());
        assert!(!host.uses_provider("example-addon"));
        let owner=uu_core::shared_host::HostOwner::claim(&config.at("device-trust")).unwrap();drop(owner);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn saved_settings_wait_for_restart_and_restart_releases_the_old_listener_first() {
        let root=std::env::temp_dir().join(format!("eclipse-host-restart-{}",uuid::Uuid::new_v4()));
        let config=uu_core::Config{data_dir:root.join("data"),state_dir:root.join("state"),signaling_host:"unreachable.example.invalid".into()};
        let trust=TrustStore::open(config.at("device-trust")).unwrap();
        let store=uu_core::device_book::Store::open(config.at("workspace")).unwrap();
        let ctx=egui::Context::default();
        let tcp=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let udp=std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let mut book=Book::default();
        book.sharing.service_port=tcp.local_addr().unwrap().port();
        book.sharing.discovery_port=udp.local_addr().unwrap().port();
        book.sharing.audio=false;book.sharing.control=false;
        drop((tcp,udp));
        store.sharing(book.sharing.clone()).unwrap();
        let calls=Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed=calls.clone();
        let mut host=HostUi::with_startup(move |uu_core::firewall::Ports {service,discovery,..}| {
            let mut calls=observed.lock().unwrap();
            let _new=std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,service))
                .expect("startup must finish before the new listener binds");
            if let Some(&(previous,_))=calls.last() {
                let _old=std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,previous))
                    .expect("restart must release the old listener before startup");
            }
            calls.push((service,discovery));
            Ok(None)
        });
        host.start(config.clone(),book.clone(),trust.clone(),&ctx).unwrap();
        poll_until(&mut host,&ctx,|h|h.statuses().iter().any(|(_,s)|matches!(s,EndpointStatus::Ready)));
        assert_eq!(*calls.lock().unwrap(),[(book.sharing.service_port,book.sharing.discovery_port)]);
        let old_port=book.sharing.service_port;
        let next=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        book.sharing.service_port=next.local_addr().unwrap().port();
        book.sharing.audio=true;
        store.sharing(book.sharing.clone()).unwrap();
        assert!(host.changes_pending(&store.read().unwrap().sharing));
        assert!(!host.active_sharing.as_ref().unwrap().audio);
        let mut saved = store.read().unwrap().sharing;
        saved.plugin_services=vec!["example-addon".into()];
        store.sharing(saved).unwrap();
        assert!(!host.uses_provider("example-addon"), "a saved extension entrance is inactive until restart");
        store.sharing(book.sharing.clone()).unwrap();
        assert!(std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,old_port)).is_err());
        let mut invalid=book.clone();invalid.sharing.name.clear();
        assert!(host.restart(config.clone(),invalid,trust.clone(),&ctx).is_err());
        assert!(!host.stopping());
        drop(next);
        host.restart(config,store.read().unwrap(),trust,&ctx).unwrap();
        poll_until(&mut host,&ctx,|h|!h.stopping()&&h.active_sharing.as_ref().is_some_and(|s|s.audio)&&h.statuses().iter().any(|(_,s)|matches!(s,EndpointStatus::Ready)));
        assert_eq!(*calls.lock().unwrap(),[(old_port,book.sharing.discovery_port),(book.sharing.service_port,book.sharing.discovery_port)]);
        assert!(!host.changes_pending(&book.sharing));
        let _old=std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,old_port)).unwrap();
        assert!(std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,book.sharing.service_port)).is_err());
        host.stop();poll_until(&mut host,&ctx,|h|!h.running());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn shared_host_reports_port_conflicts_and_releases_all_listeners_and_ownership_on_stop() {
        let root =
            std::env::temp_dir().join(format!("eclipse-sharing-ui-{}", uuid::Uuid::new_v4()));
        let config = uu_core::Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: "unreachable.example.invalid".into(),
        };
        let trust = TrustStore::open(config.at("device-trust")).unwrap();
        let ctx = egui::Context::default();
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let mut book = Book::default();
        book.sharing.audio = false;
        book.sharing.control = false;
        book.sharing.service_port = tcp.local_addr().unwrap().port();
        book.sharing.discovery_port = udp.local_addr().unwrap().port();
        let mut host = host_ui();
        host.start(config.clone(), book.clone(), trust.clone(), &ctx)
            .unwrap();
        poll_until(&mut host, &ctx, |host| !host.running());
        assert!(host.statuses().iter().any(
            |(_, status)| matches!(status,EndpointStatus::Error(text) if text.contains("IP"))
        ));
        drop(tcp);
        drop(udp);
        host.start(config.clone(), book.clone(), trust.clone(), &ctx)
            .unwrap();
        poll_until(&mut host, &ctx, |h| {
            h.statuses()
                .iter()
                .any(|(_, s)| matches!(s, EndpointStatus::Ready))
        });
        assert!(std::net::TcpListener::bind((
            std::net::Ipv4Addr::LOCALHOST,
            book.sharing.service_port
        ))
        .is_err());
        let mut other = host_ui();
        assert!(other
            .start(config.clone(), book.clone(), trust, &ctx)
            .is_err());
        assert!(
            host.access
                .as_ref()
                .unwrap()
                .sessions
                .active_peer()
                .is_none(),
            "starting listeners alone never acquires media"
        );
        assert!(host.pairing_open(),"starting the server accepts pairing without a second switch");
        host.stop();
        assert!(!host.pairing_open());
        poll_until(&mut host, &ctx, |host| !host.running());
        let _tcp =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, book.sharing.service_port))
                .unwrap();
        let _udp = std::net::UdpSocket::bind((
            std::net::Ipv4Addr::UNSPECIFIED,
            book.sharing.discovery_port,
        ))
        .unwrap();
        let _owner = uu_core::shared_host::HostOwner::claim(&config.at("device-trust")).unwrap();
        drop(_owner);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn stop_during_startup_never_binds_the_listener() {
        let root=std::env::temp_dir().join(format!("eclipse-host-startup-stop-{}",uuid::Uuid::new_v4()));
        let config=uu_core::Config{data_dir:root.join("data"),state_dir:root.join("state"),signaling_host:"unreachable.example.invalid".into()};
        let trust=TrustStore::open(config.at("device-trust")).unwrap();
        let tcp=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let udp=std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let mut book=Book::default();
        book.sharing.service_port=tcp.local_addr().unwrap().port();
        book.sharing.discovery_port=udp.local_addr().unwrap().port();
        book.sharing.audio=false;book.sharing.control=false;
        let service=book.sharing.service_port;
        drop((tcp,udp));
        let (entered,waiting)=mpsc::channel();
        let (release,wait)=mpsc::channel();
        let wait=std::sync::Mutex::new(wait);
        let mut host=HostUi::with_startup(move |_| {
            entered.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(None)
        });
        let ctx=egui::Context::default();
        host.start(config,book,trust,&ctx).unwrap();
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        host.stop();
        release.send(()).unwrap();
        poll_until(&mut host,&ctx,|h|!h.running());
        assert!(!host.statuses().iter().any(|(_,status)|matches!(status,EndpointStatus::Ready)));
        let _listener=std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,service)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
#[derive(Clone)]
struct Startup(Arc<dyn Fn(uu_core::firewall::Ports)->anyhow::Result<Option<String>> + Send + Sync>);
impl Default for Startup {
    fn default()->Self {
        Self(Arc::new(|ports| {
            #[cfg(windows)] {super::service_ui::prepare_foreground_firewall(ports)}
            #[cfg(not(windows))] {let _=ports;Ok(None)}
        }))
    }
}
struct Worker {
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}
struct Pending {
    id: String,
    name: String,
    respond: Option<tokio::sync::oneshot::Sender<Option<PairApproval>>>,
    status: watch::Receiver<PairStatus>,
    code: crate::pairing_ui::IncomingCode,
    control: bool,
    manage:Option<bool>,
    temporary:bool,
}
pub(super) struct SessionView {
    pub id:String,
    pub name:String,
    pub status:HostStatus,
    pub input:InputPermissions,
    pub max_input:InputPermissions,
    pub fps:u32,
    pub bitrate_kbps:u32,
    pub display:Option<i32>,
    pub displays:Vec<uu_core::screen_control::RemoteScreen>,
}

#[derive(Default)]
pub(super) struct HostUi {
    startup: Startup,
    worker: Option<Worker>,
    events: Option<mpsc::Receiver<Event>>,
    requests: Option<async_mpsc::UnboundedReceiver<PairRequest>>,
    handle: Option<lan::Handle>,
    pub access: Option<Arc<Access>>,
    endpoints: Vec<uu_core::host_runtime::Endpoint>,
    #[cfg(test)]
    generated_servers: Vec<uu_core::host_runtime::EndpointSnapshot>,
    #[cfg(test)]
    generated_notice: Option<uu_core::device_auth::AssistanceNotice>,
    pending: Vec<Pending>,
    pub notice: String,
    notice_changed_at: Option<std::time::Instant>,
    last_notice: String,
    stopping: bool,
    allow_control: bool,
    active_sharing: Option<uu_core::device_book::Sharing>,
    active_services: Vec<uu_core::device_book::Service>,
    restart: Option<(uu_core::Config, Book, TrustStore)>,
    restart_context:Option<(uu_core::Config,TrustStore)>,
    file_picker: crate::host_sessions::FilePushPicker,
}
impl HostUi {
    #[cfg(test)]
    fn with_startup(startup:impl Fn(uu_core::firewall::Ports)->anyhow::Result<Option<String>> + Send + Sync + 'static)->Self {
        Self{startup:Startup(Arc::new(startup)),..Self::default()}
    }
    pub fn running(&self) -> bool {
        self.worker.is_some()
    }
    pub fn stopping(&self) -> bool {
        self.stopping
    }
    pub fn changes_pending(&self,saved:&uu_core::device_book::Sharing)->bool {
        self.active_sharing.as_ref().is_some_and(|active|active!=saved)
    }
    #[cfg(not(windows))]
    pub fn connection_services_current(&self, saved: &[uu_core::device_book::Service]) -> bool {
        self.running() && !self.stopping && self.active_services.len() == saved.len()
            && self.active_services.iter().zip(saved).all(|(active, saved)| active.same_saved_configuration(saved))
    }
    pub fn uses_provider(&self,id:&str) -> bool {
        self.endpoints.iter().any(|entry|entry.provider.as_deref()==Some(id))
            || self.restart.as_ref().is_some_and(|(_,book,_)|book.sharing.plugin_services.iter().any(|provider|provider==id))
    }
    pub fn restart(&mut self,config:uu_core::Config,book:Book,trust:TrustStore,ctx:&egui::Context)->anyhow::Result<()> {
        book.sharing.validate()?;
        let preferences=uu_core::plugins::Preferences::load(&config).unwrap_or_default();
        anyhow::ensure!(book.sharing.ip_enabled || book.sharing.mesh_enabled() || !uu_core::plugins::registry().host_services(&preferences,&book.sharing.plugin_services).is_empty() || book.services.iter().any(|s|s.host_enabled),"{}", uu_i18n::format!("请先启用至少一个连接入口"));
        if !self.running() {return self.start(config,book,trust,ctx);}
        anyhow::ensure!(!self.stopping,"{}", uu_i18n::format!("服务正在停止，请稍后重试"));
        self.stop();
        self.restart=Some((config,book,trust));
        self.notice=uu_i18n::text("正在停止旧服务，清理完成后应用已保存配置…").into();
        Ok(())
    }
    pub fn notice_is_error(&self) -> bool {
        super::ui_feedback::looks_like_error(&self.notice)
    }
    pub fn clear_notice(&mut self) {
        self.notice.clear();
        self.last_notice.clear();
        self.notice_changed_at = None;
    }
    pub fn statuses(&self) -> Vec<(String, EndpointStatus)> {
        self.endpoints
            .iter()
            .map(|e| (e.snapshot().name, e.state.borrow().clone()))
            .collect()
    }
    #[cfg(test)]
    pub fn generated_assistance(
        &mut self,
        services: &[uu_core::device_book::Service],
        notice: Option<uu_core::device_auth::AssistanceNotice>,
        degraded: bool,
    ) {
        use uu_core::host_runtime::{EndpointIdentity, EndpointSnapshot};
        self.worker = Some(Worker { stop: watch::channel(false).0, task: None });
        self.generated_servers = vec![
            EndpointSnapshot { identity: EndpointIdentity::Ip, name: "IP".into(), status: EndpointStatus::Ready },
            EndpointSnapshot { identity: EndpointIdentity::CommunityMesh, name: "DHT".into(), status: EndpointStatus::Ready },
        ];
        self.generated_servers.extend(services.iter().enumerate().map(|(i, service)| EndpointSnapshot {
            identity: EndpointIdentity::Server { id: service.id.clone(), address: service.address.clone() },
            name: service.name.clone(),
            status: if degraded && i == 1 {
                EndpointStatus::Error(uu_i18n::text("连接超时").into())
            } else {
                EndpointStatus::Ready
            },
        }));
        self.generated_notice = notice;
    }

    pub fn endpoint_snapshots(&self) -> Vec<uu_core::host_runtime::EndpointSnapshot> {
        #[cfg(test)]
        if !self.generated_servers.is_empty() { return self.generated_servers.clone(); }
        self.endpoints.iter().map(uu_core::host_runtime::Endpoint::snapshot).collect()
    }
    pub fn reconnect_account(&self, identity: &uu_core::host_runtime::EndpointIdentity) -> anyhow::Result<()> {
        anyhow::ensure!(!self.stopping, "{}", uu_i18n::text("本机共享正在停止。"));
        uu_core::host_runtime::reconnect_account(&self.endpoints, identity)
    }
    pub fn sessions(&self) -> Vec<SessionView> {
        let Some(access)=&self.access else{return Vec::new();};
        access.sessions.details().into_iter().map(|(id,peer,status)| {
            let record=access.peer_permissions(&peer).ok().flatten();
            let name=record.as_ref().map(|(d,_)|d.name.clone()).unwrap_or_else(||uu_i18n::text("已授权设备").into());
            let permissions=record.map(|(_,p)|p).unwrap_or(Permissions::VIEW);
            let control=access.sessions.session_control_snapshot(&id);
            let input=control.as_ref().map_or_else(||permissions.input_permissions(),|c|c.input);
            let max_input=control.as_ref().map_or_else(||permissions.input_permissions(),|c|c.max_input);
            let fps=control.as_ref().map_or(0,|c|c.fps);
            let bitrate_kbps=control.as_ref().map_or(0,|c|c.bitrate_kbps);
            let display=control.as_ref().and_then(|c|c.display);
            let displays=control.map_or_else(Vec::new,|c|c.displays);
            SessionView{id,name,status,input,max_input,fps,bitrate_kbps,display,displays}
        }).collect()
    }
    pub(super) fn session_summary(&self) -> crate::host_sessions::Summary {
        let Some(access)=&self.access else {return Default::default();};
        let sessions=access.sessions.sessions();
        crate::host_sessions::Summary {
            devices:crate::host_sessions::device_count(sessions.iter().map(|(id,peer)|(id.as_str(),peer.as_str()))),
            paused:access.sessions.input_state().keyboard_mouse_paused,
        }
    }
    pub(super) fn session_center(&mut self, ui: &mut egui::Ui) {
        let Some(access) = self.access.clone() else {
            ui.weak(uu_i18n::text("开启本机共享后，可在这里管理连接。"));
            return;
        };
        let service = access.sessions.administration.lock().unwrap().clone();
        let Some(service) = service else {
            ui.weak(uu_i18n::text("主机管理尚未就绪。"));
            return;
        };
        match service.execute_local_manager(&access, uu_core::host_admin::Request::SessionCenter) {
            Ok(uu_core::host_admin::Response::SessionCenter { center }) => {
                let ctx = ui.ctx().clone();
                for action in crate::host_sessions::show(ui, &center) {
                    match action {
                        crate::host_sessions::Action::Request(request) => {
                            if let Err(error) = service.execute_local_manager(&access, request) {
                                ui.colored_label(
                                    crate::theme::palette(ui.visuals()).warning,
                                    error.to_string(),
                                );
                            }
                        }
                        crate::host_sessions::Action::ChooseFiles { session } => {
                            self.file_picker.request(session, false, &ctx);
                        }
                        crate::host_sessions::Action::ChooseFolder { session } => {
                            self.file_picker.request(session, true, &ctx);
                        }
                    }
                }
            }
            Err(error) => {
                ui.label(error.to_string());
            }
            _ => {
                ui.weak(uu_i18n::text("主机管理尚未就绪。"));
            }
        }
    }
    pub fn set_session_input(&self, session:&str, input:InputPermissions) -> anyhow::Result<()> {
        let access=self.access.as_ref().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("本机共享未运行")))?;
        access.sessions.set_session_input(session,input)
    }
    pub fn set_session_quality(&self, session:&str, update:uu_core::native_quality::Update) -> anyhow::Result<()> {
        let access=self.access.as_ref().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("本机共享未运行")))?;
        access.sessions.set_session_quality(session,update)
    }
    pub fn set_session_display(&self, session:&str, id:i32) -> anyhow::Result<()> {
        let access=self.access.as_ref().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("本机共享未运行")))?;
        access.sessions.set_session_display(session,id)
    }
    pub fn disconnect_session(&self, id:&str) {
        if let Some(access)=&self.access {access.sessions.disconnect_session(id);}
    }
    pub fn pairing_open(&self) -> bool {
        self.access.as_ref().is_some_and(|a| a.pairing.is_open())
    }
    pub fn community_ready(&self, identity: &uu_core::host_runtime::EndpointIdentity) -> bool {
        !self.stopping && self.endpoints.iter().any(|endpoint| {
            endpoint.identity == *identity
                && matches!(*endpoint.state.borrow(), EndpointStatus::Ready)
        })
    }
    pub fn community_contact(&self, identity: &uu_core::host_runtime::EndpointIdentity, config:Option<&uu_core::Config>) -> anyhow::Result<String> {
        anyhow::ensure!(self.community_ready(identity), "{}", uu_i18n::text("社区节点尚未上线"));
        let access = self.access.as_ref().ok_or_else(|| anyhow::anyhow!("本机共享未运行"))?;
        let active = self.active_sharing.as_ref().ok_or_else(|| anyhow::anyhow!("服务配置不可用"))?;
        uu_core::internet::community::community_mesh_contact(config.ok_or_else(||anyhow::anyhow!("{}",uu_i18n::text("当前配置不可用")))?,access,active)
    }
    pub fn allow_pairing(&mut self) {
        if let Some(access) = &self.access {
            access.pairing.open();
        }
        if let Some(handle) = &self.handle {
            handle.allow_pairing();
        }
        self.notice =
            uu_i18n::text("已允许新设备配对。请在控制端发起连接，再输入控制端显示的配对码。").into();
    }
    pub fn close_pairing(&mut self) {
        if let Some(access) = &self.access {
            access.pairing.close();
        }
        if let Some(handle) = &self.handle {
            handle.close_pairing();
        }
    }
    pub fn stop(&mut self) {
        self.restart=None;
        self.close_pairing();
        if let Some(access) = &self.access {
            access.sessions.disconnect();
        }
        if let Some(handle) = &self.handle {
            handle.stop_session();
        }
        if let Some(worker) = &self.worker {
            worker.stop.send_replace(true);
            self.stopping = true;
        }
    }
    pub fn disconnect(&self) {
        if let Some(access) = &self.access {
            access.sessions.disconnect();
        }
        if let Some(handle) = &self.handle {
            handle.stop_session();
        }
    }
    pub fn server_id(&self) -> Option<&str> {
        self.handle.as_ref().map(|h| h.server_id())
    }
    pub fn start(
        &mut self,
        config: uu_core::Config,
        book: Book,
        trust: TrustStore,
        ctx: &egui::Context,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.running(), "{}", uu_i18n::format!("共享已经开启"));
        #[cfg(windows)] {self.notice=uu_i18n::text("正在检查防火墙，缺少规则时将请求管理员配置…").into();}
        let (send, events) = mpsc::channel();
        let factory = book.sharing.clipboard.then(|| {
            let send = send.clone();
            Arc::new(move |_id: &str| {
                let state = Arc::new(uu_core::clipboard::Clipboard::default());
                state.enabled.store(true, Ordering::Release);
                send.send(Event::Clipboard(state.clone()))
                    .map_err(|_| anyhow::anyhow!("{}", uu_i18n::format!("共享界面已关闭")))?;
                Ok(state)
            }) as lan::ClipboardFactory
        });
        let restart_send = send.clone();
        let restart_context = ctx.clone();
        let forward = send.clone();
        let prepared = uu_core::host_runtime::prepare(config.clone(), book.clone(), trust, factory,
            move || {
                restart_send.send(Event::Restart).map_err(|_|anyhow::anyhow!("{}", uu_i18n::format!("服务管理窗口已经关闭")))?;
                restart_context.request_repaint(); Ok(())
            },
            move |event| {
                let event = match event {
                    uu_core::host_runtime::Event::Listening(handle) => Event::Listening(handle),
                    uu_core::host_runtime::Event::Legacy(event) => Event::Legacy(event),
                    uu_core::host_runtime::Event::Notice(message) => Event::Notice(message),
                    uu_core::host_runtime::Event::Connected(record) => {
                        crate::connection_notice::show(&record);
                        return;
                    },
                };
                let _ = forward.send(event);
            },
        )?;
        let access = prepared.access;
        let pair_requests = prepared.requests;
        let endpoints = prepared.endpoints;
        self.restart_context = Some((config, access.store.clone()));
        let (stop, receiver) = watch::channel(false);
        let context = ctx.clone();
        let startup=self.startup.clone();
        let task = std::thread::Builder::new().name("eclipse-shared-host".into()).spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
                let result = runtime.block_on(prepared.runner.run_with_startup(receiver, move |ports|(startup.0)(ports)));
                runtime.shutdown_timeout(Duration::from_secs(2));
                result
            })();
            if let Err(error) = result { let _ = send.send(Event::Notice(uu_i18n::format!("无法开启共享：{error:#}"))); }
            let _ = send.send(Event::Ended);
            context.request_repaint();
        })?;
        self.worker = Some(Worker {
            stop,
            task: Some(task),
        });
        self.events = Some(events);
        self.requests = Some(pair_requests);
        self.access = Some(access);
        self.endpoints = endpoints;
        self.allow_control = book.sharing.control;
        self.active_services = book.services;
        self.active_sharing=Some(book.sharing);
        self.stopping = false;
        self.notice.clear();
        Ok(())
    }
    fn poll_file_picker(&mut self, ctx: &egui::Context) {
        let Some(access) = &self.access else { return; };
        let Some(service) = access.sessions.administration.lock().unwrap().clone() else { return; };
        if !self.file_picker.busy() {
            if let Some(picker) = service.take_picker(access) {
                self.file_picker.requested(picker, ctx);
            }
        }
        if let Some(request) = self.file_picker.poll() {
            match service.execute_local_manager(access, request) {
                Ok(uu_core::host_admin::Response::FilesQueued { selected }) => {
                    self.notice = uu_i18n::format!("已请求向控制端发送 {selected} 个所选项目。");
                }
                Ok(_) => {}
                Err(error) => self.notice = error.to_string(),
            }
        }
    }
    pub fn poll(&mut self, ctx: &egui::Context, window: isize) {
        if !self.stopping { self.poll_file_picker(ctx); }
        let mut restart_requested=false;
        if self.notice != self.last_notice {
            self.last_notice = self.notice.clone();
            self.notice_changed_at = (!self.notice.is_empty()).then(std::time::Instant::now);
        }
        if !self.notice.is_empty()
            && !super::ui_feedback::looks_like_error(&self.notice)
            && self.notice_changed_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(2))
        {
            self.notice.clear();
            self.last_notice.clear();
            self.notice_changed_at = None;
        }
        if self.notice_changed_at.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.running() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if let Some(events) = &self.events {
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::Listening(handle) => self.handle = Some(handle),
                    Event::Notice(message) => self.notice = message,
                    Event::Clipboard(state) => {
                        if self.stopping {
                            state.stopped.store(true, Ordering::Release);
                            state.enabled.store(false, Ordering::Release);
                        } else if let Err(error) =
                            super::clipboard::start_host(state.clone(), window)
                        {
                            state.status(uu_i18n::format!("剪贴板不可用：{error}"));
                        }
                    }
                    Event::Legacy(event) => match event {
                        // The unified host delivers pairing via its Access receiver.
                        lan::Event::Pairing(_) | lan::Event::PairingEnded(_) => {},
                        lan::Event::Warning(message) => self.notice = message,
                        _ => {}
                    },
                    Event::Ended => {}
                    Event::Restart=>restart_requested=true,
                }
            }
        }
        if let Some(requests) = &mut self.requests {
            while let Ok(request) = requests.try_recv() {
                self.pending.push(Pending {
                    id: request.id,
                    name: request.device.name,
                    respond: Some(request.respond),
                    status: request.status,
                    code: Default::default(),
                    control: self.allow_control,
                    manage:None,
                    temporary:request.method==uu_core::device_auth::PairingMethod::TemporaryCode,
                });
            }
        }
        self.pending.retain(|p| match *p.status.borrow() {
            PairStatus::Paired => {
                self.notice = uu_i18n::format!("已保存 {} 的设备授权", p.name);
                false
            }
            PairStatus::Failed => {
                self.notice = uu_i18n::format!("{} 的配对未完成，请核对短码后重新发起。", p.name);
                false
            }
            _ => true,
        });
        if restart_requested&&!self.stopping {
            let result=(||->anyhow::Result<()> {
                let (config,trust)=self.restart_context.clone().ok_or_else(||anyhow::anyhow!("{}", uu_i18n::format!("服务管理已关闭")))?;
                let book=uu_core::device_book::Store::open(config.at("device-trust"))?.read()?;
                self.restart(config,book,trust,ctx)
            })();
            if let Err(error)=result {self.notice=uu_i18n::format!("远程重启服务失败：{error:#}");}
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|w| w.task.as_ref().is_some_and(|t| t.is_finished()))
        {
            self.worker = None;
            self.handle = None;
            self.access = None;
            self.events = None;
            self.requests = None;
            self.pending.clear();
            self.stopping = false;
            self.active_sharing=None;
            self.active_services.clear();
        }
        if !self.running() {
            if let Some((config,book,trust))=self.restart.take() {
                if let Err(error)=self.start(config,book,trust,ctx) {
                    self.notice=uu_i18n::format!("重新启动服务失败：{error:#}");
                }
            }
        }
    }
    pub fn assistance_notice(&self) -> Option<uu_core::device_auth::AssistanceNotice> {
        #[cfg(test)]
        if let Some(notice) = &self.generated_notice { return Some(notice.clone()); }
        let pairing = &self.access.as_ref()?.pairing;
        if pairing.assistance_review().is_some() { return None; }
        pairing.assistance_notice()
    }
    pub fn dialogs(&mut self, ctx: &egui::Context) -> bool {
        if let Some(access) = &self.access {
            if let Some(review) = access.pairing.assistance_review() {
                let (announce, decision) = crate::pairing_ui::review_assistance(ctx, &review, true);
                if let Some(allow) = decision {
                    if let Err(error) = access.pairing.review_assistance(review.id, allow) {
                        self.notice = error.to_string();
                    }
                }
                return announce;
            }
        }
        let Some(pending) = self.pending.first_mut() else { return false; };
        let announce = pending.code.announce_once();
        let waiting = pending.respond.is_some() && *pending.status.borrow() == PairStatus::Waiting;
        let mut reject = false;
        let closed = crate::pairing_ui::incoming_dialog(
            ctx, egui::Id::new(("device-pair", &pending.id)), &pending.name, waiting, |ui| {
                if !waiting {
                    ui.spinner();
                    ui.label(uu_i18n::text("正在核验并保存设备身份…"));
                    return;
                }
                ui.label(uu_i18n::text("输入控制端显示的配对码："));
                pending.code.show(ui);
                ui.add_enabled_ui(self.allow_control, |ui| {
                    crate::theme::switch(ui, &mut pending.control, uu_i18n::text("允许键盘、鼠标和手柄控制"));
                });
                ui.weak(if pending.temporary { uu_i18n::text("本次为临时配对。批准后撤销此前长期授权，仅允许这次串流，断开后必须重新配对。") } else { uu_i18n::text("批准后记住这台设备，以后连接不再输入配对码。") });
                let mut permission = if pending.control { Permissions::CONTROL } else { Permissions::VIEW };
                let mut details = permission.details();
                let mut manage = pending.manage.unwrap_or(details.manage_server);
                if crate::theme::switch(ui, &mut manage, uu_i18n::text("允许管理服务配置和连接权限")).changed() {
                    pending.manage = Some(manage);
                }
                if let Some(manage) = pending.manage {
                    details.manage_server = manage;
                    permission = permission.with_details(details);
                }
                let approval = pending.code.approve(permission);
                ui.horizontal_wrapped(|ui| {
                    reject = ui.add(crate::theme::secondary_button(uu_i18n::text("拒绝"))).clicked();
                    if ui.add_enabled(approval.is_some(), crate::theme::primary_button(if pending.temporary {
                        uu_i18n::text("允许本次串流")
                    } else { uu_i18n::text("允许并保存设备") })).clicked() {
                        if let Some(respond) = pending.respond.take() {
                            let _ = respond.send(approval);
                        }
                        pending.code.clear();
                    }
                });
            },
        );
        if reject || closed {
            let pending = self.pending.remove(0);
            if let Some(respond) = pending.respond {
                let _ = respond.send(None);
            }
        }
        announce

    }
}

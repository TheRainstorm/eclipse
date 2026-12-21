//! A drag stays on its originating input actor. Only the destination surface
//! changes its coordinates. Both views must belong to the same live device.
use super::*;

#[derive(Clone)]
pub(super) struct Surface {
    mapping: uu_capture::DesktopMapping,
    id: uuid::Uuid,
    revision: u64,
    grant_epoch: u64,
}

pub(super) struct Destination {
    pub mapping: uu_capture::DesktopMapping,
    pub revision: u64,
    grant_epoch: u64,
    pub(super) worker: Arc<WorkerState>,
    source_stop: watch::Receiver<bool>,
    target_stop: watch::Receiver<bool>,
}

impl Destination {
    pub(super) fn same_surface(&self, other: &Self) -> bool {
        self.revision == other.revision && self.grant_epoch == other.grant_epoch && Arc::ptr_eq(&self.worker, &other.worker)
            && self.mapping.same_binding(&other.mapping)
    }

    pub(super) fn live(&self) -> bool {
        self.source_stop.has_changed().is_ok() && !*self.source_stop.borrow()
            && self.target_stop.has_changed().is_ok() && !*self.target_stop.borrow()
            && !self.worker.stop.load(Ordering::Acquire) && self.worker.available.load(Ordering::Acquire)
            && self.worker.allowed.load(Ordering::Acquire) & 2 != 0
            && self.worker.mouse_grant_epoch.load(Ordering::Acquire) == self.grant_epoch
    }
}

impl HostControl {
    fn current_drag_surface(&self) -> Option<Surface> {
        let worker = self.worker.as_ref()?;
        if !self.drag_requested.load(Ordering::Acquire) || self.stable_capture_monitor().is_none()
            || !self.session.lock().unwrap().as_ref().is_some_and(|s| s.session_id.is_some() && s.browser_share.is_none())
            || !self.input_permissions().mouse || !worker.available()
        {
            return None;
        }
        let mapping = worker.state.mapping.read().unwrap().clone()?;
        let revision = mapping.live_revision()?;
        let grant_epoch = worker.state.mouse_grant_epoch.load(Ordering::Acquire);
        let mut current = self.drag_surface.lock().unwrap();
        if current.as_ref().is_none_or(|s| !s.mapping.same_binding(&mapping) || s.revision != revision || s.grant_epoch != grant_epoch) {
            *current = Some(Surface { mapping, id: uuid::Uuid::new_v4(), revision, grant_epoch });
        }
        current.clone()
    }

    pub(crate) fn drag_surface_id(&self) -> Option<uuid::Uuid> {
        Some(self.current_drag_surface()?.id)
    }

    fn drag_destination(&self, surface: uuid::Uuid) -> Option<Destination> {
        if self.drag_surface_id().is_none() { return None; }
        let session = self.session.lock().unwrap().clone()?;
        let (target, source_stop, target_stop) = session.access.sessions.drag_target(
            session.session_id.as_deref()?, self, surface,
        )?;
        let state = &target.worker.as_ref()?.state;
        // Recheck after leaving the session gate. A new capture or a revoke
        // and regrant invalidates even coordinates already in flight on SCTP.
        let binding = target.current_drag_surface().filter(|binding| binding.id == surface)?;
        Some(Destination { mapping: binding.mapping, revision: binding.revision, grant_epoch: binding.grant_epoch,
            worker: state.clone(), source_stop, target_stop })
    }

    pub(super) fn drag_absolute(&self, surface: uuid::Uuid, x: u16, y: u16) -> bool {
        let Some(worker) = &self.worker else { return false; };
        if !worker.keyboard_mouse_ready() { return false; }
        let Some(target) = self.drag_destination(surface) else { return false; };
        worker.touch();
        worker.enqueue(Some(InputCommand::Absolute { x, y }), None, Some(target), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{Fixture, wait, wait_for_grant};
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drag_uses_only_a_siblings_live_mouse_surface_and_keeps_one_press() {
        use crate::{device_trust::{InputPermissions, Permissions}, shared_host::{Access, SessionContext, SessionGate}};
        use uu_input::{InputEvent, MouseButton};
        let directory = tempfile::tempdir().unwrap();
        let gate = Arc::new(SessionGate::default());
        let access = Arc::new(Access {
            store: crate::device_trust::TrustStore::open(directory.path()).unwrap(),
            pairing: Arc::new(crate::device_auth::PairingControl::new(mpsc::unbounded_channel().0)),
            sessions: gate.clone(), name: "test".into(),
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let make = async |peer: &str, origin| {
            let lease = gate.claim(peer).unwrap();
            let bounds = uu_capture::DesktopRect { x: origin, y: -50, width: 800, height: 600 };
            let mapping = uu_capture::DesktopMapping::new(bounds).with_monitor_interface(&format!("test-{origin}"));
            let host = HostControl::with_injector(true, Some(bounds), None,
                Some(Box::new(Fixture { events: events.clone(), releases: Arc::default() })), gate.input.clone()).await;
            host.follow_desktop_mapping(Some(mapping.clone()));
            host.set_permissions(Permissions::CONTROL);
            host.set_session(Some(SessionContext { access: access.clone(), peer: peer.into(),
                permissions: Permissions::CONTROL, session_id: Some(lease.id().into()), browser_share: None }));
            gate.attach_control(lease.id(), host.clone());
            gate.connected(lease.id());
            assert!(host.drag_surface_id().is_none(), "legacy viewers never advertise a surface");
            wait(|| host.worker.as_ref().unwrap().available()).await;
            (host, lease, mapping)
        };
        let (source, _source_lease, origin) = make("viewer", 0).await;
        let (destination, dest_lease, mapping) = make("viewer", -800).await;
        let (other, _other_lease, _) = make("another-viewer", 800).await;
        let connect = async |host: &Arc<HostControl>, requested| {
            use crate::native_media::NativePeer;
            use crate::direct_ice::{InternetIce, IpRoute};
            use crate::stream_ports::UdpRange;
            let ip = "127.0.0.47".parse().unwrap();
            // Run four real sockets alongside the ordinary native tests,
            // independently of their ten default streaming ports.
            let ice = InternetIce::for_ip(IpRoute {
                local: ip, peer: ip, browser: false, pair_only: false, cleartext: false,
            }).with_udp_range(UdpRange { first: 49152, last: u16::MAX });
            let mut server = NativePeer::new_direct(&ice, None, true).await.unwrap();
            let mut client = NativePeer::new_direct(&ice, None, false).await.unwrap();
            host.attach(&server.pc, server.tasks.clone());
            let channel = client.pc.create_data_channel("eclipse-control-v1", None).await.unwrap();
            let (sender, receiver) = crate::native_input::channel(requested);
            let stats = Arc::new(MediaStats::default());
            let mut controls = ViewerControl::new(channel, stats.clone(), Some(receiver));
            server.remote(client.description(true).await.unwrap(), ip).await.unwrap();
            client.remote(server.description(false).await.unwrap(), ip).await.unwrap();
            let (a, b) = tokio::join!(server.connected(), client.connected()); a.unwrap(); b.unwrap();
            let task = tokio::spawn(async move { controls.run(false).await });
            wait(|| stats.drag_surface().is_some() && stats.capabilities.allows(Capability::Input) == requested).await;
            (server, client, task, sender, stats)
        };
        let (origin_server, origin_client, origin_control, sender, _) = connect(&source, true).await;
        let (dest_server, dest_client, dest_control, _dest_sender, dest_stats) = connect(&destination, false).await;
        other.drag_requested.store(true, Ordering::Release);
        let destination_id = dest_stats.drag_surface().unwrap();
        let worker = source.worker.as_ref().unwrap();
        wait_for_grant(worker).await;
        assert!(!destination.worker.as_ref().unwrap().state.enabled.load(Ordering::Acquire),
            "an unfocused target need not acquire input ownership");
        assert!(!source.drag_absolute(other.drag_surface_id().unwrap(), 0, 0), "another viewer's target is never eligible");
        assert!(!source.drag_absolute(source.drag_surface_id().unwrap(), 0, 0));
        let barrier = async |command| {
            let (ack, reply) = oneshot::channel();
            assert!(worker.push_with_ack(command, Some(ack)));
            assert!(reply.await.is_ok());
        };
        assert!(source.drag_absolute(destination_id, 0, 0));
        barrier(InputCommand::Absolute { x: 0, y: 0 }).await;
        assert_eq!(events.lock().unwrap().as_slice(), &[InputEvent::MouseMoveAbsolute { x: 0, y: -50 }],
            "a surface cannot claim an idle pointer");
        assert!(origin.wait_for_pointer_motion(Instant::now() + Duration::from_secs(1)));
        assert!(!mapping.wait_for_pointer_motion(Instant::now()));
        let button = |pressed| InputCommand::Button { button: MouseButton::Left, pressed };
        // All three events traverse the viewer FIFO, real DTLS/SCTP channel
        // and host FIFO. The OS injector is the sole recording boundary.
        sender.send(button(true)).unwrap();
        sender.drag_absolute(destination_id, 0, 65535).unwrap();
        sender.send(button(false)).unwrap();
        wait(|| events.lock().unwrap().len() == 4).await;
        assert_eq!(&events.lock().unwrap()[1..], &[
            InputEvent::MouseButton { button: MouseButton::Left, pressed: true },
            InputEvent::MouseMoveAbsolute { x: -800, y: 549 },
            InputEvent::MouseButton { button: MouseButton::Left, pressed: false },
        ]);
        assert!(mapping.wait_for_pointer_motion(Instant::now()));
        assert!(!origin.wait_for_pointer_motion(Instant::now()));
        let pending = source.drag_destination(destination_id).unwrap();
        gate.set_session_input(dest_lease.id(), InputPermissions::NONE).unwrap();
        assert!(!source.drag_absolute(destination_id, 0, 0), "a revoked mouse grant is immediately ineligible");
        gate.set_session_input(dest_lease.id(), InputPermissions::ALL).unwrap();
        barrier(button(true)).await;
        assert!(worker.enqueue(Some(InputCommand::Absolute { x: 12, y: 12 }), None, Some(pending), None));
        barrier(button(false)).await;
        assert_eq!(events.lock().unwrap().len(), 6, "queued movement cannot survive a revoke and regrant");
        assert!(!mapping.wait_for_pointer_motion(Instant::now()));

        assert!(!source.drag_absolute(destination_id, 0, 0), "on-wire coordinates cannot outlive their grant");
        let renewed_id = destination.drag_surface_id().unwrap();
        let pending = source.drag_destination(renewed_id).unwrap();
        let replacement = uu_capture::DesktopMapping::new(mapping.get().unwrap()).with_monitor_interface("replacement");
        destination.follow_desktop_mapping(Some(replacement.clone()));
        assert!(!source.drag_absolute(renewed_id, 0, 0), "a new binding at revision zero needs its own surface ID");
        barrier(button(true)).await;
        assert!(worker.enqueue(Some(InputCommand::Absolute { x: 0, y: 0 }), None, Some(pending), None));
        barrier(button(false)).await;
        assert_eq!(events.lock().unwrap().len(), 8);
        let renewed_id = destination.drag_surface_id().unwrap();
        let pending = source.drag_destination(renewed_id).unwrap();
        replacement.update(None);
        assert!(!source.drag_absolute(renewed_id, 0, 0), "a retired capture cannot receive a drag");
        replacement.update(Some(uu_capture::DesktopRect { x: -801, y: 0, width: 801, height: 600 }));
        wait(|| destination.drag_surface_id().is_some()).await;
        barrier(button(true)).await;
        assert!(worker.enqueue(Some(InputCommand::Absolute { x: 13, y: 13 }), None, Some(pending), None));
        barrier(button(false)).await;
        assert_eq!(events.lock().unwrap().len(), 10, "queued movement cannot target a replacement capture");
        assert!(!source.drag_absolute(renewed_id, 0, 0), "a replaced capture has its own wire ID");
        let latest_id = destination.drag_surface_id().unwrap();
        dest_lease.cancel();
        assert!(!source.drag_absolute(latest_id, 0, 0));
        source.stop().await;
        destination.stop().await;
        other.stop().await;
        origin_client.close().await; origin_server.close().await; origin_control.abort();
        dest_client.close().await; dest_server.close().await; dest_control.abort();
    }
}

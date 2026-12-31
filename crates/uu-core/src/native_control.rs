//! Optional control extension over the existing native SCTP channel.
//! TLS Offer/Answer remain unchanged so a 0.2 peer can continue viewing.
use crate::{
    capabilities::Capability,
    host_input::Collaboration,
    media::{ControlHealth, MediaStats},
    native_displays::hdr,
    native_input::{InputCommand, NativeInputReceiver, NextInput, QueuedInput},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc,oneshot, watch, Notify},
    time::timeout,
};
use uu_input::{DesktopRect, InputInjector};
use webrtc::{
    data_channel::{data_channel_state::RTCDataChannelState, RTCDataChannel},
    peer_connection::RTCPeerConnection,
};

const MAX_CONTROL: usize = 16 * 1024;
pub(crate) const WEB_TEXT_ATTRIBUTE: &str = "x-eclipse-web-text-v1";
const LEASE: Duration = Duration::from_secs(5);
const KEYBOARD_MOUSE_IDLE: Duration = Duration::from_millis(500);
const INPUT_QUEUE_CAPACITY: usize = 128;
mod drag;
mod heartbeat;
mod protocol_input;
pub use protocol_input::InputSession;
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Packet {
    DesktopStatus { status: crate::host_lock::Status },
    DesktopCurrentLock { locked: bool },
    DesktopExitLockSupported,
    LockDesktop { request: u64 },
    DesktopLocked { request: u64, error: Option<String> },
    SystemActionsSupported { capabilities: crate::host_lock::SystemActionCapabilities },
    SystemAction { request: u64, action: crate::host_lock::SystemAction },
    SystemActionDone { request: u64, error: Option<String> },
    SessionEnding,
    SessionEndingWithLock { lock: bool },
    SessionEndingAck,
    Quality {request:u64,settings:crate::native_quality::Update},
    QualityApplied {applied:crate::native_quality::Applied},
    AdminStatus {available:bool},
    SessionCenterSupported,
    RequestCollaborationStatus,
    CollaborationStatus { mode: Collaboration },
    ServerManaged {managed:bool},
    AdminRequest {request:u64,command:crate::host_admin::Request},
    AdminResponse {request:u64,response:crate::host_admin::Response},
    AdminApply {request:u64},
    Displays { catalog:crate::screen_control::RemoteScreens },
    SelectDisplay { request:u64, id:i32 },
    ApplyDisplay { request:u64 },
    DisplaySelected { request:u64, accepted:bool, restart:bool },
    DisplayModeChanged,
    PrivacyRequest { command: crate::remote_privacy::Command },
    PrivacyState { reply: crate::remote_privacy::Reply },
    DisplayHdrSupported,
    DisplayHdrRequest { command: hdr::Command },
    DisplayHdrResponse { reply: hdr::Reply },
    ChatSupported,
    ChatMessage { id: u64, text: String, timestamp_ms: u64 },
    Ping { sequence: u64 },
    Pong { sequence: u64 },
    RequestInput { enabled: bool },
    RequestExactModes,
    ExactModes { modes: Option<Vec<crate::native_displays::ExactMode>>, current: Option<crate::native_displays::ExactMode> },
    RequestDragSurface,
    DragSurface { surface: Option<uuid::Uuid> },
    DragAbsolute { surface: uuid::Uuid, x: u16, y: u16 },
    TextInput { value: String },
    InputStatus { available: bool, enabled: bool },
    Input { event: InputCommand },
    Telemetry { version:u8, stages:crate::native_timing::HostSnapshot },
    InputMeasured { sequence:u64, event:InputCommand },
    InputApplied { sequence:u64, queue_us:u32, inject_us:u32 },
    // Advertised independently: old strict peers ignore this new message and
    // continue using InputMeasured/InputApplied without altered JSON fields.
    InputTimingSupport { version:u8 },
    InputMeasuredTimed { sequence:u64, event:InputCommand },
    InputAppliedTimed {
        sequence:u64, queue_us:u32, inject_us:u32,
        #[serde(with="crate::video_e2e::Stamp")]
        received:crate::video_e2e::WireClockStamp,
        #[serde(with="crate::video_e2e::Stamp")]
        injected:crate::video_e2e::WireClockStamp,
    },
}
fn parse(data: &[u8]) -> Option<Packet> {
    if data.len() > MAX_CONTROL {
        return None;
    }
    serde_json::from_slice(data).ok()
}
async fn send(channel: &RTCDataChannel, packet: Packet) -> Result<()> {
    let bytes = serde_json::to_vec(&packet)?;
    timeout(Duration::from_millis(200), channel.send(&bytes.into()))
        .await
        .context("native control send timed out")??;
    Ok(())
}

pub(crate) async fn send_session_ending(channel: &RTCDataChannel, exit_lock: Option<bool>) -> Result<()> {
    let packet = exit_lock.map_or(Packet::SessionEnding, |lock| Packet::SessionEndingWithLock { lock });
    send(channel, packet).await
}

struct KeyboardOwner {
    lease: crate::input_ownership::Lease,
    last_activity: Instant,
    held: uu_input::HeldInput,
}
impl KeyboardOwner {
    fn new(lease: crate::input_ownership::Lease) -> Self {
        Self { lease, last_activity: Instant::now(), held: Default::default() }
    }
}
struct WorkerState {
    text_supported: AtomicBool,
    pointer_supported: AtomicBool,
    collaboration: Mutex<(Collaboration, Instant)>,
    mapping:std::sync::RwLock<Option<uu_capture::DesktopMapping>>,
    mapping_applied_epoch:AtomicU64,
    allowed: std::sync::atomic::AtomicU8,
    mouse_grant_epoch: AtomicU64,
    gamepads: Mutex<Option<Arc<crate::native_gamepad::Worker>>>,
    gamepad_error: Mutex<Option<String>>,
    authority: Arc<crate::input_ownership::Authority>,
    ownership: Mutex<Option<KeyboardOwner>>,
    available: AtomicBool,
    enabled: AtomicBool,
    stop: AtomicBool,
    epoch: AtomicU64,
    applied_epoch: AtomicU64,
    seen: Mutex<Instant>,
    applied: AtomicU64,
    coalesced_absolute: AtomicU64,
    submitted: AtomicU64,
    contended: AtomicU64,
    errors: AtomicU64,
    failure: Mutex<Option<String>>,
    timing:Arc<crate::native_timing::HostTiming>,
}
impl WorkerState {
    fn change_mode(&self, next: Collaboration) {
        let mut current = self.collaboration.lock().unwrap();
        if current.0 != next {
            *current = (next, Instant::now());
            self.mouse_grant_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }
    fn keyboard_gate(&self) -> (Collaboration, crate::host_input::Gate) {
        let (mode, changed) = *self.collaboration.lock().unwrap();
        let mut gate = self.authority.priority.keyboard_mouse(mode);
        gate.accept_after = gate.accept_after.max(changed);
        (mode, gate)
    }
    fn set_allowed(&self, mask: u8) {
        if mask & 2 == 0 { self.change_mode(Collaboration::Off); }
        if (self.allowed.swap(mask, Ordering::AcqRel) ^ mask) & 2 != 0 {
            self.mouse_grant_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }
    fn mapping_ready(&self)->bool {
        self.mapping.read().unwrap().as_ref().is_none_or(|mapping|mapping.live_revision()==Some(self.mapping_applied_epoch.load(Ordering::Acquire)))
    }
    fn release(&self, injector: &mut dyn InputInjector, final_release: bool) -> bool {
        let mut ownership = self.ownership.lock().unwrap();
        let keyboard = injector.release_all();
        let pads=self.gamepads.lock().unwrap().clone();
        let controllers = pads.as_ref().is_none_or(|pads|pads.reset());
        let result = keyboard.is_ok() && controllers;
        if let Err(error)=keyboard {*self.failure.lock().unwrap()=Some(error.to_string());}
        else if !controllers {*self.failure.lock().unwrap()=Some(uu_i18n::text("虚拟手柄释放失败").into());}
        if final_release {if let Some(pads)=pads {pads.stop();}}
        // Keep ownership while retrying cleanup. Only an unrecoverable final
        // shutdown poisons the host; a temporary desktop transition must not.
        if !result && final_release {if let Some(owner)=ownership.as_ref(){owner.lease.poison();}}
        if result { ownership.take(); }
        result
    }
    fn suspend(&self,error:String) {
        self.enabled.store(false,Ordering::Release);
        if self.available.swap(false,Ordering::AcqRel) {
            self.epoch.fetch_add(1,Ordering::AcqRel);
            self.errors.fetch_add(1,Ordering::Relaxed);
            tracing::warn!(%error,"native input suspended; retrying owned input cleanup");
        }
        *self.failure.lock().unwrap()=Some(error);
    }
}
struct InputApplied {queue_us:u32,inject_us:u32,injected:Option<crate::video_e2e::WireClockStamp>}
struct InputJob {destination: Option<drag::Destination>,epoch:u64,mapping_epoch:Option<u64>,command:Option<InputCommand>,text:Option<String>,queued:Instant,reply:Option<oneshot::Sender<InputApplied>>}
impl InputJob {
    fn latest_absolute(
        mut self,
        rx: &Receiver<Self>,
        pending: &mut Option<Self>,
        accept_after: Instant,
        coalesced: &AtomicU64,
    ) -> Self {
        if !matches!(self.command, Some(InputCommand::Absolute { .. })) {
            return self;
        }
        // Positions already waiting behind a slow injection can replace one
        // another. Edges, relative movement and changes of scope keep order.
        // Cap the drain even if the producer keeps refilling the queue.
        let mut skipped = 0;
        for _ in 1..INPUT_QUEUE_CAPACITY {
            let Ok(next) = rx.try_recv() else { break; };
            let same_surface = match (&self.destination, &next.destination) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_surface(b),
                _ => false,
            };
            if !same_surface || next.epoch != self.epoch
                || next.mapping_epoch != self.mapping_epoch
                || next.queued < accept_after
                || !matches!(next.command, Some(InputCommand::Absolute { .. }))
            {
                *pending = Some(next);
                break;
            }
            // Only the position actually injected owns its timing reply.
            self = next;
            skipped += 1;
        }
        if skipped > 0 {
            coalesced.fetch_add(skipped, Ordering::Relaxed);
        }
        self
    }
}
struct InputWorker {
    state: Arc<WorkerState>,
    tx: SyncSender<InputJob>,
    task: Mutex<Option<std::thread::JoinHandle<()>>>,
}
impl InputWorker {
    async fn start(rect: DesktopRect,timing:Arc<crate::native_timing::HostTiming>,authority:Arc<crate::input_ownership::Authority>) -> Result<Arc<Self>> {
        Self::with_timing_factory(rect, uu_input::default_injector,timing,authority).await
    }
    #[cfg(test)]
    async fn with_factory<F>(rect: DesktopRect, factory: F) -> Result<Arc<Self>>
    where F:FnOnce()->std::result::Result<Box<dyn InputInjector>,uu_input::InputError>+Send+'static {
        Self::with_timing_factory(rect,factory,Arc::default(),Arc::default()).await
    }
    async fn with_timing_factory<F>(rect: DesktopRect, factory: F,timing:Arc<crate::native_timing::HostTiming>,authority:Arc<crate::input_ownership::Authority>) -> Result<Arc<Self>>
    where
        F: FnOnce() -> std::result::Result<Box<dyn InputInjector>, uu_input::InputError>
            + Send
            + 'static,
    {
        let state = Arc::new(WorkerState {
            text_supported:AtomicBool::new(false),
            pointer_supported: AtomicBool::new(false),
            collaboration: Mutex::new((Collaboration::Off, Instant::now())),
            mapping:std::sync::RwLock::new(None),mapping_applied_epoch:AtomicU64::new(0),
            allowed:std::sync::atomic::AtomicU8::new(7), mouse_grant_epoch: AtomicU64::new(0),
            gamepads:Mutex::new(None),gamepad_error:Mutex::new(None),
            authority, ownership: Mutex::new(None),
            available: AtomicBool::new(false),
            enabled: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            applied_epoch: AtomicU64::new(0),
            seen: Mutex::new(Instant::now()),
            applied: AtomicU64::new(0),
            coalesced_absolute: AtomicU64::new(0),
            submitted: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            failure: Mutex::new(None),
            timing,
        });
        let (tx, rx) = sync_channel::<InputJob>(INPUT_QUEUE_CAPACITY);
        let (ready, boot) = oneshot::channel();
        let actor = state.clone();
        let task = std::thread::Builder::new()
            .name("native-input".into())
            .spawn(move || {
                let mut injector = match factory() {
                    Ok(i) => i,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                actor.available.store(true, Ordering::Release);
                actor.text_supported.store(injector.supports_text(),Ordering::Release);
                actor.pointer_supported.store(injector.supports_independent_pointer(), Ordering::Release);
                if ready.send(Ok(())).is_err() {
                    return;
                }
                let mut epoch = 0;
                let mut keyboard_paused = false;
                let mut keyboard_cutoff = actor.keyboard_gate().1.accept_after;
                let mut independent = false;
                let mut positioned = false;
                let mut mapped_rect=Some(rect);
                let mut mapped_epoch=None;
                let mut pending = None;
                loop {
                    let received = match pending.take() {
                        Some(job) => Ok(job),
                        None => rx.recv_timeout(Duration::from_millis(50)),
                    };
                    if actor.stop.load(Ordering::Acquire) {
                        break;
                    }
                    if !actor.available.load(Ordering::Acquire) {
                        // Drop queued events from the old grant. Never replay
                        // failed presses; the viewer requests a fresh grant.
                        if actor.release(&mut *injector,false) {
                            epoch=actor.epoch.load(Ordering::Acquire);
                            actor.applied_epoch.store(epoch,Ordering::Release);
                            *actor.failure.lock().unwrap()=None;
                            actor.available.store(true,Ordering::Release);
                            tracing::info!("native input cleanup recovered; waiting for a fresh control grant");
                        }
                        continue;
                    }
                    if actor.enabled.load(Ordering::Acquire)
                        && actor.seen.lock().unwrap().elapsed() > LEASE
                    {
                        actor.enabled.store(false, Ordering::Release);
                        actor.epoch.fetch_add(1, Ordering::AcqRel);
                    }
                    let current = actor.epoch.load(Ordering::Acquire);
                    if current != epoch {
                        positioned = false;
                        if !actor.release(&mut *injector, false) {
                            let error=actor.failure.lock().unwrap().clone().unwrap_or_else(||uu_i18n::text("输入释放失败").into());
                            actor.suspend(error);
                            continue;
                        }
                        epoch = current;
                        actor.applied_epoch.store(current,Ordering::Release);
                    }
                    // Keep the capture mapping lock through injection. A DXGI
                    // retirement cannot race an event into a stale physical region.
                    let mapping=actor.mapping.read().unwrap().clone();
                    let mapping_guard=mapping.as_ref().map(|mapping|mapping.lock());
                    let next_rect=match mapping_guard.as_ref() {
                        Some(bounds)=>bounds.0.as_ref().and_then(|r|DesktopRect::new(r.x,r.y,r.width,r.height).ok()),
                        None=>Some(rect),
                    };
                    let next_mapping_epoch=mapping_guard.as_ref().map(|bounds|bounds.1);
                    if next_rect!=mapped_rect || next_mapping_epoch!=mapped_epoch {
                        positioned = false;
                        if !actor.release(&mut *injector,false) {
                            actor.suspend("input geometry changed before held input could be released".into());
                            continue;
                        }
                        mapped_rect=next_rect;
                        mapped_epoch=next_mapping_epoch;
                        actor.mapping_applied_epoch.store(next_mapping_epoch.unwrap_or(0),Ordering::Release);
                    }
                    let (mode, priority) = actor.keyboard_gate();
                    let separate = mode == Collaboration::On && !priority.paused
                        && actor.enabled.load(Ordering::Acquire) && mapped_rect.is_some();
                    if separate != independent || (!keyboard_paused && (priority.paused || priority.accept_after > keyboard_cutoff)) {
                        // Host activity retires keyboard/mouse presses only.
                        // The gamepad worker keeps its own current state.
                        if let Err(error) = injector.release_all() {
                            actor.suspend(error.to_string());
                            continue;
                        }
                        actor.ownership.lock().unwrap().take();
                        positioned = false;
                        if separate != independent {
                            if let Err(error) = injector.set_independent_pointer(separate) {
                                if separate {
                                    let mut current = actor.collaboration.lock().unwrap();
                                    if current.0 == Collaboration::On && current.1 <= priority.accept_after {
                                        *current = (Collaboration::Failed, Instant::now());
                                    }
                                    tracing::warn!(%error, "collaboration unavailable, refusing shared mouse fallback");
                                } else {
                                    actor.suspend(error.to_string());
                                }
                                continue;
                            }
                            independent = separate;
                        }
                    }
                    keyboard_paused = priority.paused;
                    keyboard_cutoff = priority.accept_after;
                    let Some(rect)=mapped_rect else {continue;};
                    let idle = actor.ownership.lock().unwrap().as_ref().is_some_and(|owner|
                        owner.held.is_empty() && owner.last_activity.elapsed() >= KEYBOARD_MOUSE_IDLE);
                    if idle {
                        // Only this actor releases its injector before retiring
                        // the lease. Other clients cannot inject while cleanup
                        // is pending, and held keys/buttons prevent idle handover.
                        if let Err(error) = injector.release_all() {
                            actor.suspend(error.to_string());
                            continue;
                        }
                        actor.ownership.lock().unwrap().take();
                    }
                    match received {
                        Ok(job)
                            if job.epoch == epoch && actor.enabled.load(Ordering::Acquire)
                                && job.mapping_epoch==mapping_guard.as_ref().map(|bounds|bounds.1) =>
                        {
                            if job.command.is_none() && job.text.is_none() {continue;}
                            if priority.paused || job.queued < priority.accept_after {continue;}
                            let job = job.latest_absolute(
                                &rx, &mut pending, priority.accept_after, &actor.coalesced_absolute,
                            );
                            if job.epoch != actor.epoch.load(Ordering::Acquire)
                                || !actor.enabled.load(Ordering::Acquire)
                                || actor.collaboration.lock().unwrap().1 > keyboard_cutoff
                            {
                                continue;
                            }
                            // A desktop pointer starts at its first mapped pixel.
                            // Never click the server's initial position or apply a
                            // relative packet left in flight from game capture.
                            if independent && matches!(job.command, Some(InputCommand::Relative {..})) { continue; }
                            if independent && !positioned && matches!(job.command, Some(InputCommand::Button {..} | InputCommand::Wheel {..})) { continue; }
                            let required=match job.command {Some(InputCommand::Key{..})|None=>1,Some(InputCommand::ReleaseAll{})=>0,_=>2};
                            if required!=0 && actor.allowed.load(Ordering::Acquire)&required==0 {continue;}
                            {
                                let mut ownership = actor.ownership.lock().unwrap();
                                if job.destination.is_some() && !ownership.as_ref().is_some_and(|owner| owner.held.holds_mouse_button()) {
                                    continue;
                                }
                                if ownership.is_none() && required != 0 {
                                    *ownership = actor.authority.claim().map(KeyboardOwner::new);
                                }
                                if ownership.is_none() {
                                    if required != 0 {actor.contended.fetch_add(1, Ordering::Relaxed);}
                                    continue;
                                }
                            }
                            let queue_us=job.queued.elapsed().as_micros().min(u32::MAX as u128) as u32;
                            let started=Instant::now();
                            // Only the single held-button owner can lock another
                            // output. Never lock the same shared capture twice.
                            let target_guard;
                            let target_binding;
                            let rect = if let Some(target) = &job.destination {
                                let Some((source, source_guard)) = mapping.as_ref().zip(mapping_guard.as_ref()) else { continue; };
                                target_binding = target.worker.mapping.read().unwrap();
                                if target_binding.as_ref().is_none_or(|selected| !selected.same_binding(&target.mapping)) { continue; }
                                let bounds = if source.same_binding(&target.mapping) {
                                    source_guard
                                } else {
                                    target_guard = target.mapping.lock();
                                    &target_guard
                                };
                                if bounds.1 != target.revision || !target.live() { continue; }
                                let Some(bounds) = bounds.0 else { continue; };
                                let Ok(rect) = DesktopRect::new(bounds.x, bounds.y, bounds.width, bounds.height) else { continue; };
                                rect
                            } else { rect };
                            let event = job.command.and_then(|command| command.event(rect));
                            let result = if let Some(text)=job.text {injector.text(&text)} else {match event {
                                Some(event) => injector.inject(event),
                                None => injector.release_all(),
                            }};
                            if let Err(error)=result {
                                if matches!(error,uu_input::InputError::UnsupportedKey(_)) {
                                    actor.errors.fetch_add(1,Ordering::Relaxed);
                                    tracing::debug!(%error,"unsupported native input event skipped");
                                }else{actor.suspend(error.to_string());}
                                continue;
                            }
                            if matches!(event, Some(uu_input::InputEvent::MouseMoveAbsolute { .. })) { positioned = true; }
                            {
                                let mut ownership = actor.ownership.lock().unwrap();
                                if required == 0 { ownership.take(); }
                                else if let Some(owner) = ownership.as_mut() {
                                    owner.last_activity = Instant::now();
                                    if let Some(event) = event { owner.held.applied(event); }
                                }
                            }
                            let inject_us=started.elapsed().as_micros().min(u32::MAX as u128) as u32;
                            let injected=job.reply.as_ref().and_then(|_|actor.timing.video_e2e.input_clock_stamp());
                            actor.timing.input(queue_us,inject_us);
                            if let Some(reply)=job.reply {let _=reply.send(InputApplied{queue_us,inject_us,injected});}
                            // The successful injection is a wakeup only. The destination
                            // capture owns the actual position, including cross-output drags.
                            if matches!(event, Some(uu_input::InputEvent::MouseMoveAbsolute { .. }
                                | uu_input::InputEvent::MouseMoveRelative { .. }))
                            {
                                if let Some(output) = job.destination.as_ref().map(|target| &target.mapping).or(mapping.as_ref()) {
                                    output.pointer_moved();
                                }
                            }
                            actor.applied.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        _ => {}
                    }
                }
                actor.enabled.store(false, Ordering::Release);
                actor.available.store(false, Ordering::Release);
                if !actor.release(&mut *injector, true) {
                    actor.errors.fetch_add(1, Ordering::Relaxed);
                }
            })
            .context("cannot start authorized input thread")?;
        let worker = Arc::new(Self {
            state,
            tx,
            task: Mutex::new(Some(task)),
        });
        match boot.await.context("native input setup ended")? {
            Ok(()) => Ok(worker),
            Err(error) => {
                worker.stop().await;
                Err(error.into())
            }
        }
    }
    fn touch(&self) {
        *self.state.seen.lock().unwrap() = Instant::now();
    }
    fn available(&self) -> bool {
        self.state.available.load(Ordering::Acquire) && !self.state.stop.load(Ordering::Acquire) && self.state.mapping_ready()
    }
    fn keyboard_mouse_ready(&self) -> bool {
        self.available() && self.state.enabled.load(Ordering::Acquire)
            && self.state.allowed.load(Ordering::Acquire)&3!=0
            && !self.state.keyboard_gate().1.paused
    }
    fn wake(&self) {
        let _=self.tx.try_send(InputJob{destination:None,epoch:self.state.epoch.load(Ordering::Acquire),mapping_epoch:None,command:None,text:None,queued:Instant::now(),reply:None});
    }
    fn request(&self, enabled: bool) {
        self.touch();
        if !enabled || !self.available() {
            self.state.enabled.store(false, Ordering::Release);
            self.state.epoch.fetch_add(1, Ordering::AcqRel);
            self.wake();
            return;
        }
        let allowed=self.state.allowed.load(Ordering::Acquire);
        // A connection requests permission, not perpetual mouse ownership.
        // The input actor claims the shared lease only for real activity.
        // Gamepads remain independent of keyboard/mouse arbitration.
        let active=allowed!=0;
        if self.state.enabled.swap(active,Ordering::AcqRel)==active {return;}
        self.state.epoch.fetch_add(1, Ordering::AcqRel);
        self.wake();
    }

    fn gamepads(&self, state: uu_input::gamepad::Snapshot, generation:u64) {
        if self.state.allowed.load(Ordering::Acquire)&4==0 {return;}
        if !self.available() || !self.state.enabled.load(Ordering::Acquire) || generation!=self.state.epoch.load(Ordering::Acquire){return;}
        let mut pads=self.state.gamepads.lock().unwrap();
        if pads.is_none() {
            if state.iter().all(Option::is_none){return;}
            let weak=Arc::downgrade(&self.state);
            match crate::native_gamepad::Worker::start(Arc::new(move||weak.upgrade().map_or((0,false),|s|(s.epoch.load(Ordering::Acquire),s.enabled.load(Ordering::Acquire)&&!s.stop.load(Ordering::Acquire)&&s.applied_epoch.load(Ordering::Acquire)==s.epoch.load(Ordering::Acquire)&&s.mapping_ready())))) {
                Ok(worker)=>*pads=Some(worker),Err(error)=>{*self.state.gamepad_error.lock().unwrap()=Some(error.to_string());return;}
            }
        }
        pads.as_ref().unwrap().submit(generation,state);
    }
    fn gamepad_status(&self)->crate::native_gamepad::Status {
        self.state.gamepads.lock().unwrap().as_ref().map_or_else(||crate::native_gamepad::Status{connected:0,error:self.state.gamepad_error.lock().unwrap().clone()},|p|p.status())
    }
    fn push(&self, command: InputCommand) -> bool {
        self.push_with_ack(command,None)
    }
    fn push_with_ack(&self,command:InputCommand,reply:Option<oneshot::Sender<InputApplied>>)->bool {
        let required=match command {InputCommand::Key{..}=>1,InputCommand::ReleaseAll{}=>0,_=>2};
        if required!=0 && self.state.allowed.load(Ordering::Acquire)&required==0 {return false;}
        if !self.keyboard_mouse_ready() {return false;}
        if !self.available() || !self.state.enabled.load(Ordering::Acquire) || !command.validate() {
            return false;
        }
        self.touch();
        self.enqueue(Some(command),None,None,reply)
    }
    fn push_text(&self,text:&str)->bool {
        if !self.keyboard_mouse_ready()
            || !self.state.text_supported.load(Ordering::Acquire) || self.state.allowed.load(Ordering::Acquire)&1==0
            || text.len()>16*1024 || text.contains('\0') {return false;}
        self.touch();
        self.enqueue(None,Some(text.into()),None,None)
    }
    fn enqueue(&self,command:Option<InputCommand>,text:Option<String>,destination:Option<drag::Destination>,reply:Option<oneshot::Sender<InputApplied>>)->bool {
        self.state.submitted.fetch_add(1,Ordering::Relaxed);
        // Coordinate retirement still serializes with OS injection in the
        // actor. Ingress needs only its revision and can queue while the
        // injector holds the coordinate lock.
        let mapping_epoch = {
            let mapping = self.state.mapping.read().unwrap();
            match mapping.as_ref() {
                Some(mapping) => {
                    let Some(revision) = mapping.live_revision() else { return false; };
                    Some(revision)
                }
                None => None,
            }
        };
        match self.tx.try_send(InputJob {destination,epoch:self.state.epoch.load(Ordering::Acquire),mapping_epoch,command,text,queued:Instant::now(),reply}) {
            Ok(())=>true,
            Err(std::sync::mpsc::TrySendError::Full(_))=>{
                self.state.suspend(uu_i18n::text("输入队列积压，正在释放并恢复").into());
                false
            },
            Err(std::sync::mpsc::TrySendError::Disconnected(_))=>{
                self.state.stop.store(true,Ordering::Release);
                self.state.suspend(uu_i18n::text("输入工作线程已关闭").into());
                false
            },
        }
    }
    async fn stop(&self) {
        self.state.stop.store(true, Ordering::Release);
        self.wake();
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = tokio::task::spawn_blocking(move || task.join()).await;
        }
    }
}
impl Drop for InputWorker {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
    }
}

pub(crate) struct HostControl {
    renewing_control: AtomicBool,
    last_ping: AtomicU64,
    last_pong_queued: AtomicU64,
    pong_errors: AtomicU64,
    viewer_collaboration: AtomicBool,
    drag_surface: Mutex<Option<drag::Surface>>,
    drag_requested: AtomicBool,
    exact_modes_requested: AtomicBool,
    virtual_displays:Mutex<Option<Arc<crate::native_virtual_display::Host>>>,
    virtual_displays_registered:AtomicBool,
    cursor:Mutex<Option<crate::native_cursor::Stream>>,
    cursor_registered:AtomicBool,
    frame_trace_allowed: AtomicBool,
    frame_trace_registered: AtomicBool,
    video_e2e_registered: AtomicBool,
    quality:Mutex<Option<crate::native_quality::Runtime>>,
    quality_state:Mutex<Option<watch::Receiver<uu_media::encoder::Settings>>>,
    quality_error:Arc<Mutex<(u64,Option<String>)>>,
    session:Mutex<Option<crate::shared_host::SessionContext>>,
    server_managed:AtomicBool,
    admin_busy:AtomicBool,
    privacy_busy:AtomicBool,
    privacy_order: tokio::sync::Mutex<()>,
    privacy_announced: AtomicU64,
    privacy_input_announced: AtomicU64,
    displays:Mutex<Option<Arc<crate::native_displays::Host>>>,
    capture_mapping: std::sync::OnceLock<uu_capture::DesktopMapping>,
    #[cfg(windows)]
    hdr_operation: tokio::sync::Mutex<()>,
    display_operation: Arc<tokio::sync::Mutex<()>>,
    pending_display:Mutex<Option<u64>>,
    control_channel: Mutex<std::sync::Weak<RTCDataChannel>>,
    stopped:AtomicBool,
    pub closed:Notify,
    timing:Arc<crate::native_timing::HostTiming>,
    worker: Option<Arc<InputWorker>>,
    registered: AtomicBool,
    clipboard: Option<Arc<crate::clipboard::Clipboard>>,
    clipboard_registered: AtomicBool,
    clipboard_version: std::sync::atomic::AtomicU8,
    file_transfer_allowed: AtomicBool,
    file_transfer_tcp: AtomicBool,
    file_transfer_registered: AtomicBool,
    file_transfer_push: Mutex<Option<mpsc::UnboundedSender<crate::file_transfer::HostPushJob>>>,
    port_forward_allowed: AtomicBool,
    port_forward_registered: AtomicBool,
    gamepad_registered: AtomicBool,
    gamepad_typed: AtomicBool,
    input_limit: std::sync::atomic::AtomicU8,
    input_current: std::sync::atomic::AtomicU8,
    client_input_requested: AtomicBool,
    web_text: AtomicBool,
}
impl HostControl {
    pub(crate) fn negotiate_web_text(&self, requested: bool) -> bool {
        let supported = requested && self.worker.as_ref().is_some_and(|worker| {
            worker.state.text_supported.load(Ordering::Acquire)
        });
        self.web_text.store(supported, Ordering::Release);
        supported
    }

    fn submit_web_text(&self, value: &str) -> bool {
        self.web_text.load(Ordering::Acquire)
            && !value.is_empty() && value.len() <= 1024
            && !value.chars().any(char::is_control)
            && self.worker.as_ref().is_some_and(|worker| worker.push_text(value))
    }
    /// Metadata only, without waiting for the injector or its ownership lock.
    pub(crate) fn diagnostic_state(&self)->serde_json::Value {
        let echo = serde_json::json!({
            "received": self.last_ping.load(Ordering::Relaxed),
            "queued": self.last_pong_queued.load(Ordering::Relaxed),
            "send_errors": self.pong_errors.load(Ordering::Relaxed),
        });
        let Some(worker)=&self.worker else {return serde_json::json!({"supported":false,"echo":echo});};
        let state=&worker.state;
        let owner=state.ownership.try_lock().ok();
        let owned=owner.as_ref().map(|owner|owner.is_some());
        let held=owner.as_ref().map(|owner|owner.as_ref().is_some_and(|owner|!owner.held.is_empty()));
        let idle=owner.as_ref().and_then(|owner|owner.as_ref().map(|owner|owner.last_activity.elapsed().as_millis().min(u64::MAX as u128) as u64));
        let mapping_live=state.mapping.try_read().ok().map(|mapping|mapping.as_ref().is_none_or(|mapping|
            mapping.live_revision()==Some(state.mapping_applied_epoch.load(Ordering::Acquire))));
        serde_json::json!({"supported":true,"echo":echo,"requested":self.client_input_requested.load(Ordering::Relaxed),
            "enabled":state.enabled.load(Ordering::Relaxed),"available":state.available.load(Ordering::Relaxed),
            "mapping_live":mapping_live,"keyboard_mouse_owner":owned,"held":held,"owner_idle_ms":idle,
            "submitted":state.submitted.load(Ordering::Relaxed),"applied":state.applied.load(Ordering::Relaxed),
            "coalesced_absolute":state.coalesced_absolute.load(Ordering::Relaxed),
            "contended":state.contended.load(Ordering::Relaxed),"errors":state.errors.load(Ordering::Relaxed),
            "timing":state.timing.snapshot().input})
    }
    pub fn set_virtual_displays(&self,host:Option<Arc<crate::native_virtual_display::Host>>) {*self.virtual_displays.lock().unwrap()=host;}
    pub fn set_cursor(&self,cursor:Option<crate::native_cursor::Stream>){*self.cursor.lock().unwrap()=cursor;}
    pub fn frame_trace(&self,enabled:bool){self.frame_trace_allowed.store(enabled,Ordering::Release);}
    pub fn video_e2e(&self,enabled:bool){self.timing.video_e2e.enable(enabled);}
    pub fn clipboard_images(&self,enabled:bool){self.clipboard_version.store(if enabled{2}else{1},Ordering::Release);}
    pub fn gamepad_types(&self,enabled:bool){self.gamepad_typed.store(enabled,Ordering::Release);}
    pub fn set_quality(&self,quality:crate::native_quality::Runtime){*self.quality.lock().unwrap()=Some(quality);}
    pub fn set_quality_state(&self,state:watch::Receiver<uu_media::encoder::Settings>){*self.quality_state.lock().unwrap()=Some(state);}
    pub fn set_session(&self,session:Option<crate::shared_host::SessionContext>) {
        self.set_server_managed(session.as_ref().is_some_and(|s|s.access.sessions.input_state().policy.game_room));
        *self.session.lock().unwrap()=session;
    }
    pub(crate) fn set_server_managed(&self,managed:bool) {self.server_managed.store(managed,Ordering::Release);}
    pub(crate) fn server_managed(&self)->bool {self.server_managed.load(Ordering::Acquire)}
    pub(crate) fn keyboard_allowed(&self) -> bool { self.input_current.load(Ordering::Acquire) & 1 != 0 }
    pub(crate) fn viewer_collaboration(&self) -> bool {
        self.viewer_collaboration.load(Ordering::Acquire)
    }
    /// A transparent renewal must not silently change an independent mouse
    /// into the desktop's system pointer. Only the current session may carry
    /// its mode forward, after the live permission ceiling has been applied.
    pub(crate) fn resume_pointer_mode(&self, previous: &Self) {
        if !previous.renewing_control.load(Ordering::Acquire) || !self.input_permissions().mouse {
            return;
        }
        if let (Some(worker), Some(mode)) = (&self.worker, previous.collaboration()) {
            worker.state.change_mode(mode);
        }
    }
    pub(crate) async fn control_buffered(&self) -> Option<usize> {
        let channel = self.control_channel.lock().unwrap().upgrade()?;
        Some(channel.buffered_amount().await)
    }
    pub(crate) fn send_chat_message(&self, msg: &crate::chat::ChatMessage) -> Result<()> {
        let channel = self
            .control_channel
            .lock()
            .unwrap()
            .upgrade()
            .context(uu_i18n::text("控制通道尚未就绪"))?;
        let packet = Packet::ChatMessage {
            id: msg.id,
            text: msg.text.clone(),
            timestamp_ms: msg.timestamp_ms,
        };
        tokio::spawn(async move {
            let _ = send(&channel, packet).await;
        });
        Ok(())
    }
    fn collaboration(&self) -> Option<Collaboration> {
        let worker = self.worker.as_ref()?;
        (self.viewer_collaboration() && self.input_permissions().mouse
            && worker.state.pointer_supported.load(Ordering::Acquire))
            .then(|| worker.state.collaboration.lock().unwrap().0)
    }
    pub(crate) fn set_collaboration(&self, enabled: bool) -> Result<()> {
        ensure!(self.collaboration().is_some(), "当前串流不支持独立鼠标或没有鼠标权限");
        let worker = self.worker.as_ref().context("键鼠通路未就绪")?;
        worker.state.change_mode(if enabled {Collaboration::On} else {Collaboration::Off});
        worker.wake();
        Ok(())
    }
    async fn send_collaboration(&self, channel: &RTCDataChannel) {
        if self.viewer_collaboration() {
            let mode = self.collaboration().unwrap_or_default();
            let _ = send(channel, Packet::CollaborationStatus { mode }).await;
        }
    }
    fn desktop_status(&self) -> Option<crate::host_lock::Status> {
        let context = self.session.lock().unwrap().clone()?;
        context.access.sessions.desktop_status(Some(context.session_id.as_deref()?))
    }
    fn desktop_currently_locked(&self) -> Option<bool> {
        let context = self.session.lock().unwrap().clone()?;
        context.access.sessions.desktop_currently_locked()
    }
    async fn remote_privacy(self: Arc<Self>, channel: Arc<RTCDataChannel>, command: crate::remote_privacy::Command) {
        struct Busy<'a>(&'a AtomicBool);
        impl Drop for Busy<'_>{ fn drop(&mut self) { self.0.store(false,Ordering::Release); } }
        let _busy = if command.id == 0 { None } else {
            if self.privacy_busy.swap(true,Ordering::AcqRel) { return; }
            Some(Busy(&self.privacy_busy))
        };
        // A heartbeat may skip an announcement and retry, but a user command
        // waits for the current announcement and is acknowledged in order.
        let _ordered = if command.id == 0 {
            let Ok(guard) = self.privacy_order.try_lock() else { return };
            guard
        } else { self.privacy_order.lock().await };
        let Some(context) = self.session.lock().unwrap().clone() else {return};
        let result=tokio::task::spawn_blocking(move || {
            let id=context.session_id.as_deref()?;
            let gate=&context.access.sessions;
            gate.privacy.command(id,command,||{
                let manage=context.permissions.details().manage_server && context.access.peer_permissions(&context.peer)
                    .ok().flatten().is_some_and(|(_,p)|p.details().manage_server);
                gate.privacy_permission(id, &context.peer, manage)
            })
        }).await;
        if let Ok(Some(reply))=result {
            let screen_epoch = reply.status.screen_epoch;
            let input_epoch = reply.status.input_epoch;
            if send(&channel,Packet::PrivacyState{reply}).await.is_ok() {
                self.privacy_announced.store(screen_epoch, Ordering::Release);
                self.privacy_input_announced.store(input_epoch, Ordering::Release);
            }
        }
    }
    fn system_action_capabilities(&self) -> Option<crate::host_lock::SystemActionCapabilities> {
        let context = self.session.lock().unwrap().clone()?;
        let id = context.session_id.as_deref()?;
        let manage = context.permissions.details().manage_server
            && context
                .access
                .peer_permissions(&context.peer)
                .ok()
                .flatten()
                .is_some_and(|(_, p)| p.details().manage_server);
        let can_manage = context
            .access
            .sessions
            .privacy_permission(id, &context.peer, manage)
            .unwrap_or(false);
        let can_keyboard = context
            .access
            .sessions
            .privacy_permission(id, &context.peer, true)
            .unwrap_or(false);
        Some(crate::host_lock::system_action_capabilities(
            can_keyboard,
            can_manage,
        ))
    }
    async fn system_action(
        self: Arc<Self>,
        channel: Arc<RTCDataChannel>,
        request: u64,
        action: crate::host_lock::SystemAction,
    ) {
        if self.admin_busy.swap(true, Ordering::AcqRel) {
            let _ = send(
                &channel,
                Packet::SystemActionDone {
                    request,
                    error: Some(uu_i18n::text("另一项管理请求尚未完成").into()),
                },
            )
            .await;
            return;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.admin_busy);
        let allowed = self.system_action_capabilities().is_some_and(|caps| {
            if action.requires_manage() {
                caps.power
            } else {
                caps.sas
            }
        });
        let result = if !allowed {
            Err(anyhow::anyhow!("{}", uu_i18n::text("当前会话无权执行此系统操作")))
        } else {
            tokio::task::spawn_blocking(move || crate::host_lock::execute_system_action(action))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
        };
        let _ = send(
            &channel,
            Packet::SystemActionDone {
                request,
                error: result.err().map(|e| e.to_string().chars().take(512).collect()),
            },
        )
        .await;
    }
    async fn lock_desktop(self:Arc<Self>, channel:Arc<RTCDataChannel>, request:u64) {
        if self.admin_busy.swap(true,Ordering::AcqRel) {
            let _=send(&channel,Packet::DesktopLocked{request,error:Some(uu_i18n::text("另一项管理请求尚未完成").into())}).await; return;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_>{fn drop(&mut self){self.0.store(false,Ordering::Release);}}
        let _reset=Reset(&self.admin_busy);
        let context=self.session.lock().unwrap().clone();
        let result=match context.filter(|c|c.session_id.is_some()) {
            Some(context)=>tokio::task::spawn_blocking(move||context.access.sessions.lock_desktop(context.session_id.as_deref())).await.map_err(anyhow::Error::from).and_then(|r|r),
            None=>Err(anyhow::anyhow!("当前主机不支持锁屏")),
        };
        let locked_ok = result.is_ok();
        let _=send(&channel,Packet::DesktopLocked{request,error:result.err().map(|e|e.to_string().chars().take(512).collect())}).await;
        if locked_ok {
            let _=send(&channel,Packet::DesktopCurrentLock{locked:true}).await;
        }
    }
    fn admin_status(&self)->Packet {
        Packet::AdminStatus{available:self.session.lock().unwrap().as_ref().is_some_and(|s|s.access.sessions.administration.lock().unwrap().is_some())}
    }
    async fn administer(self:Arc<Self>,channel:Arc<RTCDataChannel>,request:u64,command:crate::host_admin::Request) {
        use crate::host_admin::Response;
        if self.admin_busy.swap(true,Ordering::AcqRel) {
            let _=send(&channel,Packet::AdminResponse{request,response:Response::Error{message:uu_i18n::text("另一项管理请求尚未完成").into()}}).await;
            return;
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {fn drop(&mut self){self.0.store(false,Ordering::Release);}}
        let _reset=Reset(&self.admin_busy);
        let context=self.session.lock().unwrap().clone();
        let service=context.as_ref().and_then(|c|c.access.sessions.administration.lock().unwrap().clone());
        let result=match (context,service) {
            (Some(context),Some(service))=>{
                let host = self.clone();
                tokio::task::spawn_blocking(move || match command {
                    crate::host_admin::Request::StreamCenter { command } =>
                        service.stream_center(&context, &host, command),
                    other => service.execute(&context, other),
                }).await.map_err(anyhow::Error::from).and_then(|r|r)
            }
            _=>Err(anyhow::anyhow!("{}", uu_i18n::format!("主机未提供连接管理"))),
        };
        if self.stopped.load(Ordering::Acquire){return;}
        let response=result.unwrap_or_else(|error|Response::Error{message:error.to_string().chars().take(512).collect()});
        let mut packet = Packet::AdminResponse {request,response};
        if serde_json::to_vec(&packet).map_or(true, |data| data.len() > MAX_CONTROL) {
            packet = Packet::AdminResponse {request,response:Response::Error{message:"主机会话信息过大，请在被控端管理".into()}};
        }
        let _=send(&channel,packet).await;
        self.send_collaboration(&channel).await;
    }
    pub fn set_permissions(&self,permissions:crate::device_trust::Permissions) {
        let details = permissions.details();
        self.file_transfer_allowed.store(details.file_transfer, Ordering::Release);
        self.port_forward_allowed.store(details.port_forward, Ordering::Release);
        let input = if self.worker.is_some() { permissions.input_permissions() } else { crate::device_trust::InputPermissions::NONE };
        self.input_limit.store(input.mask(),Ordering::Release);
        self.input_current.store(input.mask(),Ordering::Release);
        if let Some(worker)=&self.worker {
            worker.state.set_allowed(input.mask());
            let enabled=input.any()&&self.client_input_requested.load(Ordering::Acquire);
            worker.request(enabled);
        }
    }
    pub fn file_transfer_tcp(&self, enabled: bool) {
        self.file_transfer_tcp.store(enabled, Ordering::Release);
    }
    pub fn set_input_permissions(&self,input:crate::device_trust::InputPermissions)->Result<()> {
        let requested=input.mask();
        let limit=self.input_limit.load(Ordering::Acquire);
        ensure!(requested & !limit == 0,"{}",uu_i18n::text("该会话没有请求的输入权限"));
        let previous=self.input_current.swap(requested,Ordering::AcqRel);
        if let Some(worker)=&self.worker {
            worker.state.set_allowed(requested);
            if previous & !requested != 0 {
                // Revocation owns the whole active input stream: release held
                // keys and the virtual gamepad before the next channel grant.
                worker.request(false);
            }
            if requested!=0&&self.client_input_requested.load(Ordering::Acquire) {worker.request(true);}
        }
        Ok(())
    }
    pub fn input_permissions(&self)->crate::device_trust::InputPermissions {
        crate::device_trust::InputPermissions::from_mask(self.input_current.load(Ordering::Acquire))
    }
    pub fn max_input_permissions(&self)->crate::device_trust::InputPermissions {
        crate::device_trust::InputPermissions::from_mask(self.input_limit.load(Ordering::Acquire))
    }
    pub fn request_quality(&self,settings:crate::native_quality::Update)->Result<()> {
        let runtime=self.quality.lock().unwrap().clone().context(uu_i18n::text("主机尚未准备好动态画质"))?;
        let reply=runtime.request(settings)?;
        let status=self.quality_error.clone();
        let generation={let mut status=status.lock().unwrap();status.0=status.0.wrapping_add(1);status.1=None;status.0};
        let complete=async move {
            let result=match timeout(Duration::from_secs(10),reply).await {
                Ok(Ok(result))=>result.map(|_|()),
                Ok(Err(_))=>Err(uu_i18n::text("主机画质更新已经取消").into()),
                Err(_)=>Err(uu_i18n::text("主机画质更新超时").into()),
            };
            let mut status=status.lock().unwrap();
            if status.0==generation {status.1=result.err().map(|message|message.chars().take(512).collect());}
        };
        if let Ok(handle)=tokio::runtime::Handle::try_current() {
            handle.spawn(complete);
        } else {
            std::thread::spawn(move|| {
                if let Ok(runtime)=tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    runtime.block_on(complete);
                }
            });
        }
        Ok(())
    }
    pub(crate) fn push_host_files(&self, paths: Vec<std::path::PathBuf>) -> Result<()> {
        ensure!(!paths.is_empty(), "请选择要发送的文件或文件夹");
        ensure!(paths.len() <= 64, "一次最多选择 64 个文件或文件夹");
        let total_path_bytes: usize = paths.iter().map(|path| path.as_os_str().len()).sum();
        ensure!(total_path_bytes <= 64 * 1024, "所选路径总长度过大，请分批发送");
        for path in &paths {
            ensure!(path.is_absolute(), "发送路径必须是绝对路径");
            ensure!(path.as_os_str().len() <= 32 * 1024, "单个发送路径过长");
            std::fs::symlink_metadata(path).with_context(|| format!("无法读取所选路径：{}", path.display()))?;
        }
        let tx = self.file_transfer_push.lock().unwrap().clone().context(uu_i18n::text("文件传输通道尚未就绪"))?;
        std::thread::spawn(move || {
            let job = match crate::file_transfer::collect_host_push_files(&paths) {
                Ok(files) if !files.is_empty() => crate::file_transfer::HostPushJob::Files(files),
                Ok(_) => crate::file_transfer::HostPushJob::Error(uu_i18n::text("所选路径中没有可发送的普通文件").into()),
                Err(error) => crate::file_transfer::HostPushJob::Error(error.to_string()),
            };
            let _ = tx.send(job);
        });
        Ok(())
    }

    pub fn select_display(&self,id:i32)->Result<()> {
        let displays=self.displays.lock().unwrap().clone().context(uu_i18n::text("该会话不支持显示器切换"))?;
        match displays.select(id) {
            Some(false)=>Ok(()),
            Some(true)=>{displays.commit();Ok(())},
            None=>anyhow::bail!("{}",uu_i18n::text("显示器不存在或正在切换")),
        }
    }
    pub fn control_snapshot(&self)->crate::shared_host::SessionControlSnapshot {
        let displays=self.displays.lock().unwrap().clone();
        let (fps,bitrate_kbps)=self.quality_state.lock().unwrap().as_ref().map_or((0,0),|state|{
            let settings=state.borrow();(settings.fps,settings.bitrate_kbps)
        });
        let (display,displays)=displays.map_or((None,Vec::new()),|host|{
            let catalog=host.catalog();(Some(catalog.current_id),catalog.screens)
        });
        let keyboard_mouse_active=self.worker.as_ref().is_some_and(|worker|worker.keyboard_mouse_ready()
            && worker.state.ownership.lock().unwrap().is_some());
        let pads=self.worker.as_ref().map(|worker|worker.gamepad_status());
        crate::shared_host::SessionControlSnapshot{input:self.input_permissions(),max_input:self.max_input_permissions(),fps,bitrate_kbps,display,displays,
            collaboration:self.collaboration(),
            keyboard_mouse_active,gamepads:pads.as_ref().map_or(0,|pads|pads.connected),gamepad_error:pads.and_then(|pads|pads.error),
            quality_error:self.quality_error.lock().unwrap().1.clone(),file_transfer_available:self.file_transfer_push.lock().unwrap().is_some()}
    }
    #[cfg(test)]
    pub async fn new(
        allow: bool,
        rect: Option<uu_capture::DesktopRect>,
        clipboard: Option<Arc<crate::clipboard::Clipboard>>,
    ) -> Arc<Self> {
        Self::with_injector(allow,rect,clipboard,None,Arc::default()).await
    }
    pub async fn with_injector(
        allow: bool,
        rect: Option<uu_capture::DesktopRect>,
        clipboard: Option<Arc<crate::clipboard::Clipboard>>,
        injector: Option<Box<dyn InputInjector>>,
        authority: Arc<crate::input_ownership::Authority>,
    ) -> Arc<Self> {
        let timing:Arc<crate::native_timing::HostTiming>=Arc::default();
        let worker = if let Some(rect) = rect.filter(|_| allow) {
            match DesktopRect::new(rect.x, rect.y, rect.width, rect.height) {
                Ok(rect) => match match injector {
                    Some(injector)=>InputWorker::with_timing_factory(rect,move || Ok(injector),timing.clone(),authority.clone()).await,
                    None=>InputWorker::start(rect,timing.clone(),authority.clone()).await,
                } {
                    Ok(worker) => Some(worker),
                    Err(error) => {
                        tracing::warn!(%error,"native input unavailable; continuing view only");
                        None
                    }
                },
                Err(_) => None,
            }
        } else {
            None
        };
        Arc::new(Self {
            viewer_collaboration: AtomicBool::new(false),
            drag_surface: Mutex::default(), drag_requested: AtomicBool::new(false), exact_modes_requested: AtomicBool::new(false),
            virtual_displays:Mutex::new(None),virtual_displays_registered:AtomicBool::new(false),
            frame_trace_allowed:AtomicBool::new(false),frame_trace_registered:AtomicBool::new(false),
            video_e2e_registered:AtomicBool::new(false),
            quality:Mutex::new(None),
            quality_state:Mutex::new(None),
            quality_error:Arc::default(),
            session:Mutex::new(None),server_managed:AtomicBool::new(false),admin_busy:AtomicBool::new(false),privacy_busy:AtomicBool::new(false),
            privacy_order: Default::default(), privacy_announced: Default::default(), privacy_input_announced: Default::default(),
            displays:Mutex::new(None),
            capture_mapping: Default::default(),
            #[cfg(windows)]
            hdr_operation: Default::default(),
            display_operation: Arc::new(tokio::sync::Mutex::new(())),
            pending_display:Mutex::new(None),
            control_channel: Mutex::default(),
            stopped:AtomicBool::new(false),
            web_text:AtomicBool::new(false),
            closed:Notify::new(),
            timing,
            worker,
            clipboard,
            clipboard_registered: AtomicBool::new(false),
            cursor:Mutex::new(None),cursor_registered:AtomicBool::new(false),
            clipboard_version: std::sync::atomic::AtomicU8::new(1),
            file_transfer_allowed: AtomicBool::new(false),
            file_transfer_tcp: AtomicBool::new(true),
            file_transfer_registered: AtomicBool::new(false),
            file_transfer_push: Mutex::new(None),
            port_forward_allowed: AtomicBool::new(false),
            port_forward_registered: AtomicBool::new(false),
            gamepad_registered: AtomicBool::new(false),
            gamepad_typed: AtomicBool::new(false),
            input_limit: std::sync::atomic::AtomicU8::new(0),
            renewing_control: AtomicBool::new(false),
            last_ping: AtomicU64::new(0),
            last_pong_queued: AtomicU64::new(0),
            pong_errors: AtomicU64::new(0),
            input_current: std::sync::atomic::AtomicU8::new(0),
            client_input_requested:AtomicBool::new(false),
            registered: AtomicBool::new(false),
        })
    }
    pub fn follow_desktop_mapping(&self,mapping:Option<uu_capture::DesktopMapping>) {
        if let Some(binding) = mapping.as_ref().filter(|binding| binding.monitor_interface().is_some()) {
            let _ = self.capture_mapping.set(binding.clone());
        }
        if let Some(worker)=&self.worker {*worker.state.mapping.write().unwrap()=mapping;}
    }
    pub(crate) fn stable_capture_monitor(&self) -> Option<&str> {
        if self.stopped.load(Ordering::Acquire)
            || self.displays.lock().unwrap().as_ref().is_some_and(|d| d.selection_changing())
        {
            return None;
        }
        self.capture_mapping.get()?.monitor_interface()
    }
    #[cfg(windows)]
    fn hdr_capture_monitor(&self) -> Option<&str> {
        if self.session.lock().unwrap().as_ref()?.session_id.is_none() { return None; }
        self.stable_capture_monitor()
    }
    #[cfg(windows)]
    async fn display_hdr(self: Arc<Self>, channel: Arc<RTCDataChannel>, command: hdr::Command) {
        let Ok(_operation) = self.hdr_operation.try_lock() else {
            let reply = hdr::Reply { id: command.id, result: Err(uu_i18n::text("正在等待远端 HDR 确认").into()) };
            let _ = send(&channel, Packet::DisplayHdrResponse { reply }).await;
            return;
        };
        let host = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            crate::virtual_display::display_hdr(move || {
                let monitor = host.hdr_capture_monitor().ok_or_else(|| crate::virtual_display::Error::Platform(
                    uu_i18n::text("当前远端显示器已不可用").into()))?;
                Ok((monitor.to_owned(), host.keyboard_allowed() && !host.server_managed()))
            }, command.operation)
        }).await.map_err(|error| error.to_string()).and_then(|result| {
            result.map_err(|error| match error {
                crate::virtual_display::Error::Platform(message) => message,
                other => other.to_string(),
            })
        });
        // Reply before the mode-renewal notice can retire this channel.
        if !self.stopped.load(Ordering::Acquire) {
            let reply = hdr::Reply { id: command.id, result: result.map_err(|error| error.chars().take(512).collect()) };
            let _ = send(&channel, Packet::DisplayHdrResponse { reply }).await;
        }
    }
    pub fn set_displays(&self,displays:Option<Arc<crate::native_displays::Host>>){*self.displays.lock().unwrap()=displays;}
    pub fn begin_control_renewal(&self) -> Result<()> {
        let displays = self.displays.lock().unwrap().clone().context("no display for control renewal")?;
        let mut pending = self.pending_display.lock().unwrap();
        displays.renew_current()?;
        pending.take();
        self.renewing_control.store(true, Ordering::Release);
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.request(false);
        }
        Ok(())
    }
    /// Serializes host-initiated display mode renewals behind an active
    /// virtual-display replace/restore so `stage_source` and the management
    /// reply always complete before `DisplayModeChanged` retires the epoch.
    pub(crate) async fn hold_mode_renewal(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.display_operation.clone().lock_owned().await
    }
    pub(crate) async fn wait_display_operation(&self) {
        #[cfg(windows)]
        let _hdr = self.hdr_operation.lock().await;
        let _op = self.display_operation.lock().await;
    }
    pub async fn request_mode_renewal(&self, displays: &crate::native_displays::Host) -> Result<()> {
        #[cfg(windows)]
        let _hdr = self.hdr_operation.lock().await;
        let _op = self.display_operation.lock().await;
        let channel = {
            let mut pending = self.pending_display.lock().unwrap();
            // An accepted display selection uses the same confirmation. It
            // already renews capture, so it takes precedence over this notice.
            if pending.is_some() || displays.switching() {
                return Ok(());
            }
            let channel = self.control_channel.lock().unwrap().upgrade()
                .context("the viewer has no display control channel")?;
            *pending = Some(crate::native_displays::MODE_RENEWAL_REQUEST);
            channel
        };
        send(&channel, Packet::DisplayModeChanged).await
    }
    pub fn timing(&self)->Arc<crate::native_timing::HostTiming>{self.timing.clone()}
    fn status(&self) -> Packet {
        Packet::InputStatus {
            available: self.worker.as_ref().is_some_and(|w| w.available()),
            enabled: self
                .worker
                .as_ref()
                .is_some_and(|w| w.state.enabled.load(Ordering::Acquire)),
        }
    }
    pub fn attach(self: &Arc<Self>, pc: &RTCPeerConnection,tasks:Arc<crate::native_tasks::Tasks>) {
        let host = self.clone();
        pc.on_data_channel(Box::new(move |channel| {
            let host = host.clone();
            let tasks = tasks.clone();
            Box::pin(async move {
                if host.stopped.load(Ordering::Acquire){let _=channel.close().await;return;}
                if crate::native_virtual_display::accepts(&channel) && !host.virtual_displays_registered.swap(true,Ordering::AcqRel) {
                    let virtuals=host.virtual_displays.lock().unwrap().clone();
                    let displays=host.displays.lock().unwrap().clone();
                    if let (Some(virtuals),Some(displays))=(virtuals,displays) {crate::native_virtual_display::host_channel(channel,virtuals,displays,host.clone());return;}
                }
                if crate::native_cursor::accepts(&channel) && !host.cursor_registered.swap(true,Ordering::AcqRel) {
                    let source=host.cursor.lock().unwrap().clone();
                    if let Some(source)=source {crate::native_cursor::host_channel(channel,source);return;}
                }
                if crate::frame_trace::accepts_channel(&channel)
                    && host.frame_trace_allowed.load(Ordering::Acquire) && host.timing.trace.enabled()
                    && !host.frame_trace_registered.swap(true,Ordering::AcqRel) {
                    crate::frame_trace::host_channel(channel,host.timing.trace.clone());return;
                }
                if crate::video_e2e::accepts_channel(&channel)
                    && host.timing.video_e2e.enabled()
                    && !host.video_e2e_registered.swap(true,Ordering::AcqRel) {
                    crate::video_e2e::host_channel(channel,host.timing.video_e2e.clone());return;
                }
                let gamepad_label=if host.gamepad_typed.load(Ordering::Acquire){crate::native_gamepad::LABEL_V2}else{crate::native_gamepad::LABEL};
                if channel.label()==gamepad_label && !channel.ordered() && channel.max_packet_lifetime()==crate::native_gamepad::LIFETIME_MS && channel.max_retransmits()==0 && !host.gamepad_registered.swap(true,Ordering::AcqRel) {
                    host.attach_gamepads(channel);return;
                }
                let clipboard_label=if host.clipboard_version.load(Ordering::Acquire)==2 {crate::native_clipboard::LABEL_V2}else{crate::native_clipboard::LABEL};
                if channel.label() == clipboard_label
                    && channel.ordered()
                    && channel.max_retransmits() == 0
                    && channel.max_packet_lifetime() == 0
                    && !host.clipboard_registered.swap(true, Ordering::AcqRel)
                {
                    crate::native_clipboard::host(channel, host.clipboard.clone(),tasks);
                    return;
                }
                if crate::file_transfer::accepts(&channel) {
                    if !host.file_transfer_allowed.load(Ordering::Acquire)
                        || host.file_transfer_registered.swap(true, Ordering::AcqRel)
                    {
                        crate::file_transfer::reject_channel(channel);
                        return;
                    }
                    let (push_tx,push_rx)=mpsc::unbounded_channel();
                    *host.file_transfer_push.lock().unwrap()=Some(push_tx);
                    let closed_host=host.clone();
                    channel.on_close(Box::new(move||{
                        closed_host.file_transfer_registered.store(false,Ordering::Release);
                        *closed_host.file_transfer_push.lock().unwrap()=None;
                        Box::pin(async {})
                    }));
                    crate::file_transfer::host_channel(channel, crate::file_transfer::default_receive_dir(), tasks,push_rx,
                        host.file_transfer_tcp.load(Ordering::Acquire));
                    return;
                }
                if crate::port_forward::accepts(&channel)
                    && host.port_forward_allowed.load(Ordering::Acquire)
                    && !host.port_forward_registered.swap(true, Ordering::AcqRel)
                {
                    crate::port_forward::host_channel(channel, tasks);
                    return;
                }
                if channel.label() != "eclipse-control-v1"
                    || !channel.ordered()
                    || channel.max_retransmits() != 0
                    || channel.max_packet_lifetime() != 0
                    || host.registered.swap(true, Ordering::AcqRel)
                {
                    let _ = channel.close().await;
                    return;
                }
                let closed = host.clone();
                channel.on_close(Box::new(move || {
                    closed.closed.notify_one();
                    if let Some(worker) = &closed.worker {
                        worker.state.stop.store(true, Ordering::Release);
                    }
                    Box::pin(async {})
                }));
                let weak = Arc::downgrade(&channel);
                *host.control_channel.lock().unwrap() = weak.clone();
                let opened = host.clone();
                let open_channel = weak.clone();
                channel.on_open(Box::new(move || {
                    Box::pin(async move {
                        if let Some(channel) = open_channel.upgrade() {
                            tokio::spawn(opened.clone().remote_privacy(channel.clone(), crate::remote_privacy::Command::ANNOUNCE));
                            if opened.desktop_status().is_some() {
                                let _ = send(&channel, Packet::DesktopExitLockSupported).await;
                            }
                            if let Some(capabilities) = opened.system_action_capabilities() {
                                let _ = send(&channel, Packet::SystemActionsSupported { capabilities }).await;
                            }
                            #[cfg(windows)]
                            if opened.hdr_capture_monitor().is_some() {
                                let _ = send(&channel, Packet::DisplayHdrSupported).await;
                            }
                            let _ = send(&channel, Packet::ChatSupported).await;
                        }
                    })
                }));
                let handler = host.clone();
                channel.on_message(Box::new(move |message| {
                    let host = handler.clone();
                    let weak = weak.clone();
                    let packet=parse(&message.data);
                    let received=if matches!(&packet,Some(Packet::InputMeasuredTimed{..})) {host.timing.video_e2e.input_clock_stamp()}else{None};
                    Box::pin(async move {
                        let Some(channel) = weak.upgrade() else {
                            return;
                        };
                        if host.stopped.load(Ordering::Acquire){return;}
                        match packet {
                            Some(Packet::PrivacyRequest{command}) if command.id!=0 => {tokio::spawn(host.clone().remote_privacy(channel.clone(),command));},
                            Some(Packet::LockDesktop{request})=>{tokio::spawn(host.clone().lock_desktop(channel.clone(),request));},
                            Some(Packet::SystemAction{request,action})=>{tokio::spawn(host.clone().system_action(channel.clone(),request,action));},
                            #[cfg(windows)]
                            Some(Packet::DisplayHdrRequest { command }) => {
                                tokio::spawn(host.clone().display_hdr(channel.clone(), command));
                            },
                            Some(Packet::ChatMessage { id: _, text, timestamp_ms }) => {
                                if let Ok(clean) = crate::chat::sanitize_message(&text) {
                                    let ctx = host.session.lock().unwrap().clone();
                                    if let Some(ctx) = ctx {
                                        let session_id = ctx.session_id.clone().unwrap_or_default();
                                        let peer_name = ctx
                                            .access
                                            .peer_permissions(&ctx.peer)
                                            .ok()
                                            .flatten()
                                            .map(|(dev, _)| dev.name)
                                            .filter(|n| !n.is_empty())
                                            .unwrap_or_else(|| {
                                                if ctx.peer.is_empty() {
                                                    uu_i18n::text("远端协助").to_owned()
                                                } else {
                                                    ctx.peer.clone()
                                                }
                                            });
                                        ctx.access.sessions.chat.push_client_message(
                                            session_id,
                                            peer_name,
                                            clean,
                                            timestamp_ms,
                                        );
                                    }
                                }
                            },
                            Some(ending @ (Packet::SessionEnding | Packet::SessionEndingWithLock { .. })) => {
                                let exit_lock = match ending {
                                    Packet::SessionEndingWithLock { lock } => Some(lock),
                                    _ => None,
                                };
                                let context=host.session.lock().unwrap().clone();
                                if let Some(context)=context {if let Some(id)=context.session_id {context.access.sessions.session_ending(&id, exit_lock);}}
                                let _=send(&channel,Packet::SessionEndingAck).await;
                            },
                            Some(Packet::Quality{request,settings})=>{
                                if host.server_managed() {
                                    let _=send(&channel,Packet::QualityApplied{applied:crate::native_quality::Applied{request,settings,bitrate_kbps:0,error:Some(uu_i18n::text("画质由被控端服务面板控制").into())}}).await;
                                    return;
                                }
                                let quality=host.quality.lock().unwrap().clone();
                                tokio::spawn(async move {
                                    let result=async {
                                        let receiver=quality.context(uu_i18n::text("主机尚未准备好动态画质"))?.request(settings)?;
                                        timeout(Duration::from_secs(10),receiver).await.context(uu_i18n::text("主机画质更新超时"))?.context(uu_i18n::text("画质更新已经取消"))?.map_err(anyhow::Error::msg)
                                    }.await;
                                    let (bitrate_kbps,error)=match result {Ok(kbps)=>(kbps,None),Err(error)=>(0,Some(error.to_string()))};
                                    let _=send(&channel,Packet::QualityApplied{applied:crate::native_quality::Applied{request,settings,bitrate_kbps,error}}).await;
                                });
                            },
                            Some(Packet::AdminRequest{request,command})=>{
                                tokio::spawn(host.clone().administer(channel.clone(),request,command));
                            },
                            Some(Packet::AdminApply{request})=>{
                                let _=request;
                            },
                            Some(Packet::Ping { sequence }) => {
                                host.last_ping.store(sequence, Ordering::Relaxed);
                                if let Some(worker) = &host.worker {
                                    worker.request(host.client_input_requested.load(Ordering::Acquire));
                                }
                                if send(&channel, Packet::Pong { sequence }).await.is_ok() {
                                    host.last_pong_queued.store(sequence, Ordering::Relaxed);
                                } else {
                                    host.pong_errors.fetch_add(1, Ordering::Relaxed);
                                }
                                if host.session.lock().unwrap().as_ref().is_some_and(|s| s.session_id.is_some()
                                    && s.access.sessions.privacy.dismissal_changed(
                                        host.privacy_announced.load(Ordering::Acquire),
                                        host.privacy_input_announced.load(Ordering::Acquire),
                                    )) {
                                    tokio::spawn(host.clone().remote_privacy(channel.clone(), crate::remote_privacy::Command::ANNOUNCE));
                                }
                                if host.drag_requested.load(Ordering::Acquire) {
                                    let _ = send(&channel, Packet::DragSurface { surface: host.drag_surface_id() }).await;
                                }
                                let _ = send(&channel, host.status()).await;
                                host.send_collaboration(&channel).await;
                                let _ = send(&channel, host.admin_status()).await;
                                if host.session.lock().unwrap().as_ref().is_some_and(|s| s.session_id.is_some() && s.browser_share.is_none()) {
                                    let _ = send(&channel, Packet::SessionCenterSupported).await;
                                }
                                if let Some(status)=host.desktop_status(){let _=send(&channel,Packet::DesktopStatus{status}).await;}
                                if let Some(locked)=host.desktop_currently_locked(){let _=send(&channel,Packet::DesktopCurrentLock{locked}).await;}
                                if let Some(capabilities)=host.system_action_capabilities(){let _=send(&channel,Packet::SystemActionsSupported{capabilities}).await;}
                                let _ = send(&channel, Packet::ServerManaged{managed:host.server_managed()}).await;
                                let _ = send(&channel, Packet::ChatSupported).await;
                                let _ = send(&channel,Packet::Telemetry{version:1,stages:host.timing.snapshot()}).await;
                                if host.timing.video_e2e.enabled() {let _=send(&channel,Packet::InputTimingSupport{version:1}).await;}
                                let displays=host.displays.lock().unwrap().clone();
                                if let Some(displays)=displays {
                                    displays.poll_catalog();
                                    let _=send(&channel,Packet::Displays{catalog:displays.catalog()}).await;
                                    if host.exact_modes_requested.load(Ordering::Acquire) {
                                        let capture = host.stable_capture_monitor().and_then(|interface| {
                                            let rect = host.capture_mapping.get()?.get()?;
                                            Some((interface, rect.width, rect.height))
                                        });
                                        let (modes,current) = displays.exact_modes(capture);
                                        let _=send(&channel,Packet::ExactModes{modes,current}).await;
                                    }
                                }

                            }
                            Some(Packet::SelectDisplay{request,id})=>{
                                let displays=host.displays.lock().unwrap().clone();
                                let decision = {
                                    let mut pending = host.pending_display.lock().unwrap();
                                    if host.server_managed() || request == crate::native_displays::MODE_RENEWAL_REQUEST || pending.is_some() {
                                        None
                                    } else {
                                        let decision = displays.as_ref().and_then(|d| d.select(id));
                                        if decision == Some(true) {
                                            *pending = Some(request);
                                        }
                                        decision
                                    }
                                };
                                let restart=decision==Some(true);
                                let _=send(&channel,Packet::DisplaySelected{request,accepted:decision.is_some(),restart}).await;
                            },
                            Some(Packet::ApplyDisplay{request})=>{
                                let displays = host.displays.lock().unwrap().clone();
                                let mut pending = host.pending_display.lock().unwrap();
                                if *pending == Some(request) {
                                    if let Some(displays) = displays {
                                        displays.commit();
                                    }
                                    pending.take();
                                }
                            },
                            Some(Packet::RequestExactModes) => {
                                if cfg!(windows) && host.session.lock().unwrap().as_ref().is_some_and(|s| s.session_id.is_some() && s.browser_share.is_none()) {
                                    host.exact_modes_requested.store(true, Ordering::Release);
                                }
                            }
                            Some(Packet::RequestCollaborationStatus) => {
                                host.viewer_collaboration.store(true, Ordering::Release);
                                host.send_collaboration(&channel).await;
                            }
                            Some(Packet::RequestDragSurface) => {
                                host.drag_requested.store(true, Ordering::Release);
                                let _ = send(&channel, Packet::DragSurface { surface: host.drag_surface_id() }).await;
                            }
                            Some(Packet::DragAbsolute { surface, x, y }) => { host.drag_absolute(surface, x, y); }
                            Some(Packet::RequestInput { enabled }) => {
                                host.client_input_requested.store(enabled,Ordering::Release);
                                if let Some(worker) = &host.worker {
                                    worker.request(enabled);
                                }
                                let _ = send(&channel, host.status()).await;
                                let _ = send(&channel, host.admin_status()).await;
                                if host.session.lock().unwrap().as_ref().is_some_and(|s| s.session_id.is_some() && s.browser_share.is_none()) {
                                    let _ = send(&channel, Packet::SessionCenterSupported).await;
                                }
                                if let Some(status)=host.desktop_status(){let _=send(&channel,Packet::DesktopStatus{status}).await;}
                                if let Some(locked)=host.desktop_currently_locked(){let _=send(&channel,Packet::DesktopCurrentLock{locked}).await;}
                                if let Some(capabilities)=host.system_action_capabilities(){let _=send(&channel,Packet::SystemActionsSupported{capabilities}).await;}
                            }
                            Some(Packet::Input { event }) => {
                                if !host
                                    .worker
                                    .as_ref()
                                    .is_some_and(|worker| worker.push(event))
                                {
                                    let _ = send(&channel, host.status()).await;
                                }
                            }
                            Some(Packet::TextInput { value }) => {
                                if !host.submit_web_text(&value) {
                                    let _ = send(&channel, host.status()).await;
                                }
                            }
                            Some(Packet::InputMeasured{sequence,event})|Some(Packet::InputMeasuredTimed{sequence,event})=>{
                                let (reply,applied)=oneshot::channel();
                                if host.worker.as_ref().is_some_and(|worker|worker.push_with_ack(event,Some(reply))) {
                                    let weak=Arc::downgrade(&channel);
                                    tokio::spawn(async move {
                                        if let Ok(Ok(applied))=timeout(Duration::from_secs(1),applied).await {
                                            if let Some(channel)=weak.upgrade() {
                                                let packet=match (received,applied.injected) {
                                                    (Some(received),Some(injected))=>Packet::InputAppliedTimed{sequence,queue_us:applied.queue_us,inject_us:applied.inject_us,received,injected},
                                                    _=>Packet::InputApplied{sequence,queue_us:applied.queue_us,inject_us:applied.inject_us},
                                                };
                                                let _=send(&channel,packet).await;
                                            }
                                        }
                                    });
                                }else{let _=send(&channel,host.status()).await;}
                            },
                            _ => {}
                        }
                    })
                }));
            })
        }));
    }
    fn attach_gamepads(self:&Arc<Self>,channel:Arc<RTCDataChannel>) {
        let version=crate::native_gamepad::version(&channel);
        let worker=self.worker.clone();let closed=worker.clone();
        channel.on_close(Box::new(move||{if let Some(worker)=&closed{worker.gamepads([None;uu_input::gamepad::SLOTS],worker.state.epoch.load(Ordering::Acquire));}Box::pin(async{})}));
        let weak=Arc::downgrade(&channel);let last=Arc::new(AtomicU64::new(0));let reported=Arc::new(Mutex::new(Instant::now()-Duration::from_secs(1)));
        channel.on_message(Box::new(move|message|{
            let worker=worker.clone();let weak=weak.clone();let last=last.clone();let reported=reported.clone();
            Box::pin(async move {
                if let Some(crate::native_gamepad::Packet::State{version:packet_version,sequence,generation,state})=crate::native_gamepad::parse(&message.data) {
                    if packet_version!=version{return;}
                    if last.fetch_update(Ordering::AcqRel,Ordering::Acquire,|old|(sequence>old).then_some(sequence)).is_err(){return;}
                    if let Some(worker)=&worker {worker.gamepads(state,generation);}
                    let reporting={let mut at=reported.lock().unwrap();if worker.as_ref().is_some_and(|w|w.state.epoch.load(Ordering::Acquire)!=generation)||at.elapsed()>=Duration::from_secs(1){*at=Instant::now();true}else{false}};
                    if reporting {if let Some(channel)=weak.upgrade(){
                        let status=worker.as_ref().map_or_else(||crate::native_gamepad::Status{connected:0,error:Some(uu_i18n::text("被控端未允许控制或输入后端不可用").into())},|worker|worker.gamepad_status());
                        let packet=crate::native_gamepad::Packet::Status{version,connected:status.connected,generation:worker.as_ref().map_or(0,|w|w.state.epoch.load(Ordering::Acquire)),error:status.error};
                        if let Ok(bytes)=serde_json::to_vec(&packet){let _=timeout(Duration::from_millis(20),channel.send(&bytes.into())).await;}
                    }}
                }
            })
        }));
    }
    pub async fn stop(&self) {
        self.stopped.store(true,Ordering::Release);
        if let Some(clipboard) = &self.clipboard {
            if self.displays.lock().unwrap().is_none(){crate::native_clipboard::stop(clipboard);}else{crate::native_clipboard::suspend(clipboard);}
        }
        if let Some(worker) = &self.worker {
            worker.stop().await;
        }
    }
    pub fn counters(&self) -> (u64, u64) {
        self.worker.as_ref().map_or((0, 0), |w| {
            (
                w.state.applied.load(Ordering::Relaxed),
                w.state.errors.load(Ordering::Relaxed),
            )
        })
    }
}

pub(crate) struct ViewerControl {
    desktop:mpsc::Receiver<crate::host_lock::Command>,
    hdr: mpsc::Receiver<hdr::Command>,
    privacy: mpsc::Receiver<crate::remote_privacy::Command>,
    admin:mpsc::Receiver<crate::host_admin::Command>,
    chat: mpsc::Receiver<crate::chat::OutgoingMessage>,
    gamepads:Option<crate::native_gamepad::Viewer>,
    media_epoch:u64,
    channel: Arc<RTCDataChannel>,
    stats: Arc<MediaStats>,
    input: Option<NativeInputReceiver>,
    ready: Arc<Notify>,
    probe: Arc<Mutex<heartbeat::Heartbeat>>,
    requested: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
}
impl ViewerControl {
    pub fn new(
        channel: Arc<RTCDataChannel>,
        stats: Arc<MediaStats>,
        input: Option<NativeInputReceiver>,
    ) -> Self {
        let media_epoch=stats.native_media_epoch.load(Ordering::Acquire);
        let admin=stats.host_admin.attach();
        let desktop=stats.desktop_lock.attach(&channel);
        let hdr = stats.remote_hdr.attach();
        let privacy=stats.remote_privacy.attach();
        let chat = stats.chat.attach();
        stats.native_displays.receive_exact_modes(None,None);
        *stats.drag_surface.lock().unwrap() = None;
        *stats.native_quality_applied.lock().unwrap()=None;
        stats.control_open.store(0,Ordering::Release);
        stats.server_managed.store(false,Ordering::Release);
        *stats.collaboration.lock().unwrap() = Collaboration::Off;
        stats.capabilities.enable(Capability::Input,false);
        stats.native_input_available.store(false,Ordering::Release);
        stats.native_timing.reset();
        stats.rtt_updated_ms.store(0,Ordering::Relaxed);
        let requested = input
            .as_ref()
            .map(|i| i.requested.clone())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let epoch = input
            .as_ref()
            .map(|i| i.epoch.clone())
            .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
        let ready = Arc::new(Notify::new());
        let probe = Arc::new(Mutex::new(heartbeat::Heartbeat::default()));
        let opened = stats.clone();
        let notify = ready.clone();
        channel.on_open(Box::new(move || {
            if opened.native_media_epoch.load(Ordering::Acquire)!=media_epoch{return Box::pin(async {});}
            opened.control_open.store(1, Ordering::Release);
            notify.notify_one();
            Box::pin(async {})
        }));
        let closed = stats.clone();
        let notify = ready.clone();
        channel.on_close(Box::new(move || {
            if closed.native_media_epoch.load(Ordering::Acquire)!=media_epoch{return Box::pin(async {});}
            closed.native_displays.receive_exact_modes(None,None);
            *closed.drag_surface.lock().unwrap() = None;
            closed.control_open.store(0, Ordering::Release);
            closed.host_admin.disconnect();
            *closed.collaboration.lock().unwrap() = Collaboration::Off;
            closed.desktop_lock.retire();
            closed.remote_hdr.retire();
            closed.remote_privacy.retire();
            closed.chat.retire();
            closed.capabilities.enable(Capability::Input, false);
            closed
                .native_input_available
                .store(false, Ordering::Release);
            notify.notify_one();
            Box::pin(async {})
        }));
        let incoming = stats.clone();
        let requested_copy = requested.clone();
        let generation = epoch.clone();
        let probes = probe.clone();
        let admin_channel=Arc::downgrade(&channel);
        channel.on_message(Box::new(move |message| {
            if incoming.native_media_epoch.load(Ordering::Acquire)!=media_epoch
                || incoming.native_media_retired.load(Ordering::Acquire) {return Box::pin(async {});}
            match parse(&message.data) {
                Some(Packet::DesktopStatus{status})=>incoming.desktop_lock.status_received(status),
                Some(Packet::DesktopCurrentLock{locked})=>incoming.desktop_lock.current_lock_received(locked),
                Some(Packet::DesktopExitLockSupported)=>incoming.desktop_lock.exit_lock_advertised(),
                Some(Packet::DesktopLocked{request,error})=>incoming.desktop_lock.locked(request,error),
                Some(Packet::SystemActionsSupported{capabilities})=>incoming.desktop_lock.system_actions_received(capabilities),
                Some(Packet::SystemActionDone{request,error})=>incoming.desktop_lock.system_action_done(request,error),
                Some(Packet::PrivacyState{reply}) => incoming.remote_privacy.receive(reply),
                Some(Packet::DisplayHdrSupported) => incoming.remote_hdr.advertise(),
                Some(Packet::DisplayHdrResponse { reply }) => incoming.remote_hdr.receive(reply),
                Some(Packet::ChatSupported) => incoming.chat.advertise_supported(),
                Some(Packet::ChatMessage { id, text, timestamp_ms }) => {
                    incoming.chat.receive_from_host(id, text, timestamp_ms);
                }
                Some(Packet::SessionEndingAck)=>incoming.desktop_lock.ended(),
                Some(Packet::QualityApplied{applied})=>{
                    let mut previous=incoming.native_quality_applied.lock().unwrap();
                    if previous.as_ref().is_none_or(|old|applied.request>=old.request) {
                        if applied.error.is_none()&&applied.settings.validate().is_ok() {
                            let mut current=incoming.native_quality_current.lock().unwrap();
                            // An omitted mode preserves the encoder's current
                            // policy. Keep it across FPS/bitrate-only updates
                            // so source renewal does not replay the old default.
                            let rate_control=applied.settings.rate_control.or_else(||current.as_ref().and_then(|s|s.rate_control));
                            *current=Some(crate::native_quality::Update{rate_control,..applied.settings});
                            incoming.configured_fps.store(applied.settings.fps,Ordering::Release);
                        }
                        *previous=Some(applied);
                    }
                },
                Some(Packet::SessionCenterSupported)=>incoming.host_admin.center.supported.store(true,Ordering::Release),
                Some(Packet::CollaborationStatus { mode }) => *incoming.collaboration.lock().unwrap() = mode,
                Some(Packet::AdminStatus{available})=>{incoming.host_admin.available.store(available,Ordering::Release);},
                Some(Packet::ServerManaged{managed})=>{incoming.server_managed.store(managed,Ordering::Release);},
                Some(Packet::AdminResponse{request,response})=>{
                    let restart=matches!(response,crate::host_admin::Response::Saved{restart:true});
                    incoming.host_admin.receive(request,response);
                    if restart {
                        let channel=admin_channel.clone();
                        return Box::pin(async move{if let Some(channel)=channel.upgrade(){let _=send(&channel,Packet::AdminApply{request}).await;}});
                    }
                },
                Some(Packet::Displays{catalog}) if crate::native_displays::valid(&catalog)=>{
                    let changed={let mut previous=incoming.remote_screens.lock().unwrap();
                        if *previous==catalog {false}else{*previous=catalog;true}};
                    if changed || incoming.native_displays.catalog_epoch()!=media_epoch {
                        incoming.native_displays.catalog(media_epoch);
                        incoming.remote_screens_revision.fetch_add(1,Ordering::Release);
                    }
                    incoming.capabilities.enable(Capability::Displays,true);
                },
                Some(Packet::DisplaySelected{request,accepted,restart})=>incoming.native_displays.response(crate::native_displays::Response{request,accepted,restart}),
                Some(Packet::DisplayModeChanged)=>incoming.native_displays.mode_changed(),
                Some(Packet::Pong { sequence }) => {
                    let reading = {
                        let mut probe = probes.lock().unwrap();
                        probe.reply(sequence).map(|values| (values, probe.rtt.distribution_us()))
                    };
                    if let Some(((mean, deviation), distribution)) = reading {
                        *incoming.rtt_distribution_us.lock().unwrap() = distribution;
                        incoming.rtt_us.store(mean, Ordering::Relaxed);
                        incoming.rtt_ms.store(mean.div_ceil(1000),Ordering::Relaxed);
                        incoming.rtt_updated_ms.store(crate::time::now_ms(),Ordering::Relaxed);
                        incoming
                            .rtt_deviation_us
                            .store(deviation, Ordering::Relaxed);
                    }
                }
                Some(Packet::ExactModes {modes,current}) => incoming.native_displays.receive_exact_modes(modes,current),
                Some(Packet::DragSurface {surface}) => *incoming.drag_surface.lock().unwrap() = surface.map(|id| (media_epoch, id)),
                Some(Packet::InputStatus { available, enabled }) => {
                    let previous_available=incoming.native_input_available.swap(available,Ordering::AcqRel);
                    let previous_grant=incoming.capabilities.allows(Capability::Input);
                    let enabled = available && enabled && requested_copy.load(Ordering::Acquire);
                    if enabled && !incoming.capabilities.allows(Capability::Input) {
                        generation.fetch_add(1, Ordering::AcqRel);
                    }
                    incoming.capabilities.enable(Capability::Input, enabled);
                    if previous_available!=available || previous_grant!=enabled {
                        incoming.diagnostics.record(serde_json::json!({"event":"native_input_status","available":available,"granted":enabled,"requested":requested_copy.load(Ordering::Acquire)}));
                    }
                }
                Some(Packet::Telemetry{version:1,stages})=>incoming.native_timing.host(stages),
                Some(Packet::InputTimingSupport{version:1})=>incoming.native_timing.enable_timed_input(),
                Some(Packet::InputApplied{sequence,queue_us,inject_us})=>{incoming.native_timing.applied(sequence,queue_us,inject_us);},
                Some(Packet::InputAppliedTimed{sequence,queue_us,inject_us,received,injected})=>{
                    if let Some(enqueued)=incoming.native_timing.applied(sequence,queue_us,inject_us) {
                        incoming.video_e2e.input_applied(media_epoch,enqueued,received,injected);
                    }
                },
                _ => {}
            }
            Box::pin(async {})
        }));
        Self {
            desktop,
            hdr,
            privacy,
            admin,
            chat,
            gamepads:None,
            media_epoch,
            channel,
            stats,
            input,
            ready,
            probe,
            requested,
            epoch,
        }
    }
    async fn input(&self, command: InputCommand,created:Option<Instant>) -> Result<()> {
        if let Some(created)=created {self.stats.native_timing.client_queue(created);}
        let timed=self.stats.native_timing.timed_input();
        let enqueued=if timed {created.and_then(|at|self.stats.video_e2e.input_enqueued(at))}else{None};
        let measured=if matches!(command,InputCommand::ReleaseAll{}) {None}else{self.stats.native_timing.begin_input_clock(enqueued)};
        let packet=match measured {
            Some(sequence) if timed=>Packet::InputMeasuredTimed{sequence,event:command},
            Some(sequence)=>Packet::InputMeasured{sequence,event:command},None=>Packet::Input{event:command}
        };
        send(&self.channel,packet).await?;
        self.stats
            .input_messages_sent
            .fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    pub fn gamepads(&mut self, viewer:Option<crate::native_gamepad::Viewer>){self.gamepads=viewer;}
    pub async fn apply_display(&self,request:u64)->Result<()> {
        // The host keeps the old peer alive until this confirmation proves its
        // acceptance reached us. Closing immediately after send could discard
        // the buffered SCTP acceptance before the client received it.
        send(&self.channel,Packet::ApplyDisplay{request}).await?;
        timeout(Duration::from_secs(15),async{
            loop {
                if matches!(self.channel.ready_state(),RTCDataChannelState::Closing|RTCDataChannelState::Closed){break;}
                self.ready.notified().await;
            }
        }).await.context(uu_i18n::text("被控端未完成显示器切换"))?;
        Ok(())
    }
    pub fn take_input(&mut self)->Option<NativeInputReceiver>{self.input.take()}
    /// A successful return requests a negotiated media renewal. Other exits
    /// are errors handled by the existing video-only fallback.
    pub async fn run(&mut self, can_renew: bool) -> Result<()> {
        timeout(Duration::from_secs(15), async {
            loop {
                match self.channel.ready_state() {
                    RTCDataChannelState::Open => return Ok(()),
                    RTCDataChannelState::Closed | RTCDataChannelState::Closing => {
                        anyhow::bail!("native control closed")
                    }
                    _ => self.ready.notified().await,
                }
            }
        })
        .await
        .context("native control did not open")??;
        if let Some(input) = &mut self.input {
            input.mode.borrow_and_update();
            input.reset.borrow_and_update();
        }
        send(
            &self.channel,
            Packet::RequestInput {
                enabled: self.requested.load(Ordering::Acquire),
            },
        )
        .await?;
        send(&self.channel, Packet::RequestCollaborationStatus).await?;
        send(&self.channel, Packet::RequestDragSurface).await?;
        send(&self.channel, Packet::RequestExactModes).await?;
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {biased;
                // Keep the echo clock running even under continuous pointer input.
                _=ticker.tick()=>{
                    let now = Instant::now();
                    let requested = self.requested.load(Ordering::Acquire)
                        && self.stats.native_input_available.load(Ordering::Acquire);
                    let (health, sent, received) = {
                        let probe = self.probe.lock().unwrap();
                        let health = if requested {
                            probe.health(now, can_renew, self.stats.control_renewals.load(Ordering::Relaxed) > 0)
                        } else { ControlHealth::Normal };
                        (health, probe.sent, probe.received)
                    };
                    let previous = std::mem::replace(&mut *self.stats.control_health.lock().unwrap(), health);
                    if previous != health {
                        self.stats.diagnostics.record(serde_json::json!({
                            "event":"native_control_health", "state":format!("{health:?}"),
                            "epoch":self.media_epoch, "ping_sent":sent, "pong_received":received,
                        }));
                    }
                    if health == ControlHealth::Renewing {
                        self.stats.native_media_retired.store(true, Ordering::Release);
                        self.stats.capabilities.enable(Capability::Input, false);
                        self.epoch.fetch_add(1, Ordering::AcqRel);
                        self.stats.control_renewals.fetch_add(1, Ordering::Relaxed);
                        return Ok(());
                    }
                    let sequence = self.probe.lock().unwrap().begin(now);
                    send(&self.channel,Packet::Ping{sequence}).await?;
                    if self.requested.load(Ordering::Acquire) && self.stats.native_input_available.load(Ordering::Acquire) && !self.stats.capabilities.allows(Capability::Input) {
                        send(&self.channel,Packet::RequestInput{enabled:true}).await?;
                    }
                },
                Some(command)=self.desktop.recv()=>match command {
                    crate::host_lock::Command::Lock(request)=>send(&self.channel,Packet::LockDesktop{request}).await?,
                    crate::host_lock::Command::SystemAction(request,action)=>send(&self.channel,Packet::SystemAction{request,action}).await?,
                },
                Some(command)=self.admin.recv()=>{
                    send(&self.channel,Packet::AdminRequest{request:command.id,command:command.request}).await?;
                },
                Some(command)=self.privacy.recv()=>{send(&self.channel,Packet::PrivacyRequest{command}).await?;},
                Some(command)=self.hdr.recv()=>{
                    if let Err(error)=send(&self.channel,Packet::DisplayHdrRequest { command }).await {
                        self.stats.remote_hdr.receive(hdr::Reply { id: command.id, result: Err(error.to_string()) });
                    }
                },
                Some(msg)=self.chat.recv()=>{
                    let _ = send(&self.channel, Packet::ChatMessage {
                        id: msg.id,
                        text: msg.text,
                        timestamp_ms: msg.timestamp_ms,
                    }).await;
                },
                action=async{match self.input.as_mut(){Some(input)=>input.next().await,None=>std::future::pending().await}}=>{
                    match action {
                        NextInput::Quality(request,settings)=>send(&self.channel,Packet::Quality{request,settings}).await?,
                        NextInput::Display(request,id)=>{
                            if self.stats.capabilities.allows(Capability::Displays) && self.stats.native_displays.request(request){
                                send(&self.channel,Packet::SelectDisplay{request,id}).await?;
                            }
                        },
                        NextInput::Mode(enabled)=>{
                            if !enabled{self.stats.capabilities.enable(Capability::Input,false);}
                            send(&self.channel,Packet::RequestInput{enabled}).await?;
                        },
                        NextInput::Reset=>{if self.stats.capabilities.allows(Capability::Input){self.input(InputCommand::ReleaseAll{},None).await?;}},
                        NextInput::Command(envelope)=>{
                            if envelope.epoch==self.epoch.load(Ordering::Acquire)&&self.requested.load(Ordering::Acquire)&&self.stats.capabilities.allows(Capability::Input) {
                                match envelope.payload {
                                    QueuedInput::Command(command) => {
                                        if let Some(surface) = envelope.drag_surface {
                                            if self.stats.drag_surface().is_some() {
                                                if let InputCommand::Absolute{x,y} = command {
                                                    send(&self.channel, Packet::DragAbsolute { surface, x, y }).await?;
                                                }
                                            }
                                        } else { self.input(command,Some(envelope.created)).await?; }
                                    }
                                    QueuedInput::Text(value) => {
                                        if self.stats.native_text_supported.load(Ordering::Acquire) {
                                            send(&self.channel, Packet::TextInput { value: (*value).clone() }).await?;
                                        }
                                    }
                                }
                            }
                        },
                        NextInput::Closed=>{
                            self.requested.store(false,Ordering::Release);self.stats.capabilities.enable(Capability::Input,false);
                            send(&self.channel,Packet::RequestInput{enabled:false}).await?;self.input=None;
                        },
                    }
                },
            }
        }
    }
}
impl Drop for ViewerControl {
    fn drop(&mut self) {
        if self.stats.native_media_epoch.load(Ordering::Acquire)!=self.media_epoch{return;}
        self.stats.native_displays.receive_exact_modes(None,None);
        *self.stats.drag_surface.lock().unwrap() = None;
        self.stats.remote_hdr.retire();
        self.stats.chat.retire();
        *self.stats.collaboration.lock().unwrap() = Collaboration::Off;
        self.stats.remote_privacy.retire();
        self.stats.capabilities.enable(Capability::Input, false);
        self.stats
            .native_input_available
            .store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) struct Fixture {
        pub(super) events: Arc<Mutex<Vec<uu_input::InputEvent>>>,
        pub(super) releases: Arc<AtomicU64>,
    }
    impl InputInjector for Fixture {
        fn supports_independent_pointer(&self) -> bool { true }
        fn set_independent_pointer(&mut self, _: bool) -> Result<(), uu_input::InputError> { Ok(()) }
        fn inject(
            &mut self,
            event: uu_input::InputEvent,
        ) -> std::result::Result<(), uu_input::InputError> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
        fn release_all(&mut self) -> std::result::Result<(), uu_input::InputError> {
            self.releases.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    pub(super) async fn wait(check: impl Fn() -> bool) {
        timeout(Duration::from_secs(2), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    pub(super) async fn wait_for_grant(worker: &InputWorker) {
        // Requests intentionally do not block while the input actor releases
        // the previous generation. Model the control heartbeat's retry here.
        wait(|| {
            worker.request(true);
            worker.keyboard_mouse_ready()
                && worker.state.applied_epoch.load(Ordering::Acquire)==worker.state.epoch.load(Ordering::Acquire)
        })
        .await;
    }
    #[tokio::test]
    async fn collaboration_switches_on_the_owner_thread_and_never_falls_back_on_failure() {
        #[derive(Default)]
        struct Record {
            modes: Mutex<Vec<bool>>,
            events: Mutex<Vec<(bool, uu_input::InputEvent)>>,
            releases: AtomicU64,
            fail: AtomicBool,
        }
        struct Pointer(Arc<Record>, bool);
        impl InputInjector for Pointer {
            fn supports_independent_pointer(&self) -> bool { true }
            fn set_independent_pointer(&mut self, enabled: bool) -> Result<(),uu_input::InputError> {
                if enabled && self.0.fail.load(Ordering::Acquire) {
                    return Err(uu_input::InputError::Unavailable("test".into()));
                }
                self.1 = enabled;
                self.0.modes.lock().unwrap().push(enabled);
                Ok(())
            }
            fn inject(&mut self, event: uu_input::InputEvent) -> Result<(),uu_input::InputError> {
                self.0.events.lock().unwrap().push((self.1,event));
                Ok(())
            }
            fn release_all(&mut self) -> Result<(),uu_input::InputError> {
                self.0.releases.fetch_add(1,Ordering::Relaxed);
                Ok(())
            }
        }
        let record = Arc::new(Record::default());
        let host = HostControl::with_injector(true,
            Some(uu_capture::DesktopRect {x:0,y:0,width:320,height:240}),None,
            Some(Box::new(Pointer(record.clone(),false))),Arc::default()).await;
        host.set_permissions(crate::device_trust::Permissions::CONTROL);
        assert!(host.set_collaboration(true).is_err(), "strict legacy viewer");
        host.viewer_collaboration.store(true, Ordering::Release);
        let worker = host.worker.as_ref().unwrap();
        let button = InputCommand::Button {button:uu_input::MouseButton::Left,pressed:true};
        let move_to = InputCommand::Absolute { x:100, y:200 };
        wait_for_grant(worker).await;
        assert!(worker.push(button));
        wait(||record.events.lock().unwrap().len()==1).await;
        let released = record.releases.load(Ordering::Acquire);
        host.set_collaboration(true).unwrap();
        wait(||record.modes.lock().unwrap().as_slice()==[true]).await;
        assert!(record.releases.load(Ordering::Acquire)>released);
        assert!(worker.push(button));
        assert!(worker.push(InputCommand::Relative { dx:5, dy:4 }));
        assert!(worker.push(move_to));
        assert!(worker.push(button));
        wait(||record.events.lock().unwrap().len()>=3).await;
        assert_eq!(record.events.lock().unwrap().len(),3);
        assert!(record.events.lock().unwrap()[1..].iter().all(|e|e.0));
        worker.request(false);
        wait(||record.modes.lock().unwrap().as_slice()==[true,false]).await;
        assert!(!worker.push(move_to));
        assert_eq!(host.collaboration(),Some(Collaboration::On));
        wait_for_grant(worker).await;
        wait(||record.modes.lock().unwrap().len()==3).await;
        worker.state.authority.priority.pause(true);
        wait(||record.modes.lock().unwrap().len()==4).await;
        assert!(!worker.push(button));
        record.fail.store(true, Ordering::Release);
        worker.state.authority.priority.pause(false);
        wait(||host.collaboration()==Some(Collaboration::Failed)).await;
        assert!(!worker.push(move_to));
        assert_eq!(record.events.lock().unwrap().len(),3);
        host.set_collaboration(false).unwrap();
        wait_for_grant(worker).await;
        assert!(worker.push(move_to));
        wait(||record.events.lock().unwrap().len()==4).await;
        assert!(!record.events.lock().unwrap()[3].0);
        record.fail.store(false, Ordering::Release);
        host.set_collaboration(true).unwrap();
        wait(||record.modes.lock().unwrap().len()==5).await;
        host.set_input_permissions(crate::device_trust::InputPermissions::NONE).unwrap();
        wait(||record.modes.lock().unwrap().len()==6).await;
        assert!(host.set_collaboration(true).is_err());
        assert!(host.collaboration().is_none());
        worker.stop().await;
    }
    #[tokio::test]
    async fn only_successfully_injected_motion_wakes_the_capture_owner() {
        let worker = InputWorker::with_factory(DesktopRect::new(0, 0, 640, 480).unwrap(), || {
            Ok(Box::new(Fixture { events: Arc::default(), releases: Arc::default() }))
        }).await.unwrap();
        let mapping = uu_capture::DesktopMapping::new(uu_capture::DesktopRect {
            x: 0, y: 0, width: 640, height: 480,
        });
        *worker.state.mapping.write().unwrap() = Some(mapping.clone());
        let moved = || mapping.wait_for_pointer_motion(Instant::now());
        assert!(!worker.push(InputCommand::Relative { dx: 1, dy: 2 }));
        assert!(!moved());
        wait_for_grant(&worker).await;
        for (i, (command, expected)) in [
            (InputCommand::Key { usage: 4, pressed: true }, false),
            (InputCommand::Absolute { x: 3, y: 4 }, true),
            (InputCommand::Wheel { dx: 0, dy: 1 }, false),
            (InputCommand::Relative { dx: 5, dy: 2 }, true),
            (InputCommand::ReleaseAll {}, false),
        ].into_iter().enumerate() {
            assert!(worker.push(command));
            wait(|| worker.state.applied.load(Ordering::Acquire) == (i + 1) as u64).await;
            assert_eq!(moved(), expected);
            assert!(!moved());
        }
        worker.stop().await;
    }

    #[tokio::test]
    async fn capture_mapping_retirement_releases_held_input_and_resumes_at_new_origin() {
        let events=Arc::new(Mutex::new(Vec::new()));let releases=Arc::new(AtomicU64::new(0));
        let recorded=events.clone();let released=releases.clone();
        let worker=InputWorker::with_factory(DesktopRect::new(0,0,640,480).unwrap(),move||Ok(Box::new(Fixture{events:recorded,releases:released}))).await.unwrap();
        let mapping=uu_capture::DesktopMapping::new(uu_capture::DesktopRect{x:-200,y:50,width:640,height:480});
        *worker.state.mapping.write().unwrap()=Some(mapping.clone());
        wait_for_grant(&worker).await;
        assert!(worker.push(InputCommand::Key{usage:4,pressed:true}));
        assert!(worker.push(InputCommand::Absolute{x:0,y:0}));
        wait(||worker.state.applied.load(Ordering::Acquire)==2).await;
        assert!(matches!(events.lock().unwrap()[1],uu_input::InputEvent::MouseMoveAbsolute{x:-200,y:50}));
        let rapid_before=releases.load(Ordering::Acquire);
        // Model a complete invalidation/recovery between two input observations:
        // the rectangle is identical, but all queued/held input belongs to an
        // earlier capture generation and must still be retired.
        mapping.update(mapping.get());
        wait(||releases.load(Ordering::Acquire)>rapid_before).await;
        let released_before=releases.load(Ordering::Acquire);
        mapping.update(None);
        wait(||releases.load(Ordering::Acquire)>released_before).await;
        assert!(!worker.push(InputCommand::Key{usage:5,pressed:true}));
        tokio::time::sleep(Duration::from_millis(75)).await;
        assert_eq!(worker.state.applied.load(Ordering::Acquire),2,"retired mapping accepted an old input job");
        mapping.update(Some(uu_capture::DesktopRect{x:1280,y:-900,width:640,height:480}));
        wait_for_grant(&worker).await;
        assert!(worker.push(InputCommand::Absolute{x:u16::MAX,y:u16::MAX}));
        wait(||worker.state.applied.load(Ordering::Acquire)==3).await;
        assert!(matches!(events.lock().unwrap()[2],uu_input::InputEvent::MouseMoveAbsolute{x:1919,y:-421}));
        assert_eq!(events.lock().unwrap().len(),3,"paused input was replayed after recovery");
        worker.stop().await;
    }
    #[tokio::test]
    async fn temporary_input_failure_releases_before_regrant_and_drops_old_events() {
        struct Interrupted {fail:Arc<AtomicBool>,cleanup:Arc<AtomicBool>,events:Arc<Mutex<Vec<uu_input::InputEvent>>>}
        impl InputInjector for Interrupted {
            fn inject(&mut self,event:uu_input::InputEvent)->std::result::Result<(),uu_input::InputError>{
                if self.fail.swap(false,Ordering::AcqRel){return Err(uu_input::InputError::Unavailable("owned desktop temporarily unavailable".into()));}
                self.events.lock().unwrap().push(event);Ok(())
            }
            fn release_all(&mut self)->std::result::Result<(),uu_input::InputError>{
                if !self.cleanup.load(Ordering::Acquire){return Err(uu_input::InputError::Unavailable("owned releases temporarily blocked".into()));}Ok(())
            }
        }
        let fail=Arc::new(AtomicBool::new(false));let cleanup=Arc::new(AtomicBool::new(true));let events=Arc::new(Mutex::new(Vec::new()));
        let (failure,release,recorded)=(fail.clone(),cleanup.clone(),events.clone());
        let authority=Arc::new(crate::input_ownership::Authority::default());let rect=DesktopRect::new(0,0,640,480).unwrap();
        let a=InputWorker::with_timing_factory(rect,move||Ok(Box::new(Interrupted{fail:failure,cleanup:release,events:recorded})),Arc::default(),authority.clone()).await.unwrap();
        let b=InputWorker::with_timing_factory(rect,||Ok(Box::new(Fixture{events:Arc::default(),releases:Arc::default()})),Arc::default(),authority).await.unwrap();
        let mapping = uu_capture::DesktopMapping::new(uu_capture::DesktopRect {
            x: 0, y: 0, width: 640, height: 480,
        });
        *a.state.mapping.write().unwrap() = Some(mapping.clone());
        a.request(true);assert!(a.push(InputCommand::Key{usage:4,pressed:true}));wait(||a.state.applied.load(Ordering::Acquire)==1).await;
        cleanup.store(false,Ordering::Release);fail.store(true,Ordering::Release);
        assert!(a.push(InputCommand::Relative{dx:1,dy:1}));
        wait(||!a.available()).await;
        assert!(!mapping.wait_for_pointer_motion(Instant::now()), "failed injection woke the capture owner");
        b.request(true);
        let (ack, blocked)=oneshot::channel();
        assert!(b.push_with_ack(InputCommand::Relative{dx:1,dy:1},Some(ack)));
        assert!(blocked.await.is_err(),"failed releases retain the previous keyboard/mouse owner");
        assert_eq!(b.state.applied.load(Ordering::Acquire),0);
        assert!(!a.push(InputCommand::Key{usage:5,pressed:true}));
        cleanup.store(true,Ordering::Release);wait(||a.available()).await;
        assert!(!a.state.enabled.load(Ordering::Acquire),"backend recovery does not grant control itself");
        a.request(true);assert!(a.push(InputCommand::Key{usage:6,pressed:true}));
        wait(||a.state.applied.load(Ordering::Acquire)==2).await;
        assert_eq!(events.lock().unwrap().len(),2);
        a.request(false);wait(||a.state.ownership.lock().unwrap().is_none()).await;
        wait_for_grant(&b).await;assert!(b.push(InputCommand::Relative{dx:2,dy:2}));wait(||b.state.applied.load(Ordering::Acquire)==1).await;
        a.stop().await;b.stop().await;
    }
    #[tokio::test]
    async fn overflowing_input_queue_recovers_without_replaying_queued_presses() {
        struct Blocked {entered:Option<oneshot::Sender<()>>,gate:Arc<(Mutex<bool>,std::sync::Condvar)>}
        impl InputInjector for Blocked {
            fn inject(&mut self,_:uu_input::InputEvent)->std::result::Result<(),uu_input::InputError>{
                if let Some(entered)=self.entered.take(){let _=entered.send(());let mut open=self.gate.0.lock().unwrap();while !*open {open=self.gate.1.wait(open).unwrap();}}
                Ok(())
            }
            fn release_all(&mut self)->std::result::Result<(),uu_input::InputError>{Ok(())}
        }
        let gate=Arc::new((Mutex::new(false),std::sync::Condvar::new()));let wait_gate=gate.clone();let (started,entered)=oneshot::channel();
        let worker=InputWorker::with_factory(DesktopRect::new(0,0,640,480).unwrap(),move||Ok(Box::new(Blocked{entered:Some(started),gate:wait_gate}))).await.unwrap();
        worker.request(true);assert!(worker.push(InputCommand::Key{usage:4,pressed:true}));entered.await.unwrap();
        for _ in 0..128 {assert!(worker.push(InputCommand::Key{usage:5,pressed:true}));}
        let overflow=worker.push(InputCommand::Key{usage:5,pressed:true});
        *gate.0.lock().unwrap()=true;gate.1.notify_all();
        assert!(!overflow);assert!(!worker.state.stop.load(Ordering::Acquire));
        wait(||worker.available()).await;worker.request(true);
        assert!(worker.push(InputCommand::Key{usage:6,pressed:true}));
        wait(||worker.state.applied.load(Ordering::Acquire)==2).await;
        assert_eq!(worker.state.applied.load(Ordering::Acquire),2,"old queued events must not execute after a fresh grant");
        worker.stop().await;
    }
    #[tokio::test]
    async fn slow_injection_keeps_ingress_moving_and_skips_queued_old_positions() {
        struct BlockedDrag {
            first: Option<(oneshot::Sender<()>, Receiver<()>)>,
            events: Arc<Mutex<Vec<uu_input::InputEvent>>>,
        }
        impl InputInjector for BlockedDrag {
            fn inject(&mut self, event: uu_input::InputEvent) -> Result<(), uu_input::InputError> {
                if let Some((entered, resume)) = self.first.take() {
                    let _ = entered.send(());
                    resume.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                self.events.lock().unwrap().push(event);
                Ok(())
            }
            fn release_all(&mut self) -> Result<(), uu_input::InputError> { Ok(()) }
        }
        let rect = DesktopRect::new(0, 0, 1920, 1080).unwrap();
        let (entered, injecting) = oneshot::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = events.clone();
        let worker = InputWorker::with_factory(rect, move || {
            Ok(Box::new(BlockedDrag { first: Some((entered, blocked)), events: recorded }))
        }).await.unwrap();
        *worker.state.mapping.write().unwrap() = Some(uu_capture::DesktopMapping::new(
            uu_capture::DesktopRect { x: 0, y: 0, width: 1920, height: 1080 },
        ));
        wait_for_grant(&worker).await;
        let button = crate::native_input::MouseButton::Left;
        let press = InputCommand::Button { button, pressed: true };
        let release = InputCommand::Button { button, pressed: false };
        let wheel = InputCommand::Wheel { dx: 0, dy: 1 };
        let relative = InputCommand::Relative { dx: 3, dy: 4 };
        let position = |x: u16| InputCommand::Absolute { x: x * 500, y: 1000 };
        assert!(worker.push(press));
        injecting.await.unwrap();
        let (superseded, old_reply) = oneshot::channel();
        let (applied, new_reply) = oneshot::channel();
        let (filled, queued) = oneshot::channel();
        let sender = worker.clone();
        let send = std::thread::spawn(move || {
            let accepted = sender.push_with_ack(position(0), Some(superseded))
                && (1..49).all(|x| sender.push(position(x)))
                && sender.push_with_ack(position(49), Some(applied))
                && sender.push(wheel)
                && (50..70).all(|x| sender.push(position(x)))
                && sender.push(relative)
                && sender.push(release);
            let _ = filled.send(accepted);
        });
        let accepted = timeout(Duration::from_secs(1), queued).await;
        let _ = resume.send(());
        send.join().unwrap();
        assert!(accepted.expect("ingress waited for the blocked injector").unwrap());
        wait(|| worker.state.applied.load(Ordering::Acquire) == 6).await;
        let expected = [press, position(49), wheel, position(69), relative, release]
            .map(|command| command.event(rect).unwrap());
        assert_eq!(events.lock().unwrap().as_slice(), &expected);
        assert_eq!(worker.state.coalesced_absolute.load(Ordering::Acquire), 68);
        assert!(old_reply.await.is_err());
        assert!(new_reply.await.is_ok());
        worker.stop().await;
    }
    #[tokio::test]
    async fn unsupported_platform_key_does_not_stop_other_input() {
        struct Unsupported;
        impl InputInjector for Unsupported {
            fn inject(&mut self,event:uu_input::InputEvent)->std::result::Result<(),uu_input::InputError>{
                match event {uu_input::InputEvent::Key{key,..}=>Err(uu_input::InputError::UnsupportedKey(key.0)),_=>Ok(())}
            }
            fn release_all(&mut self)->std::result::Result<(),uu_input::InputError>{Ok(())}
        }
        let worker=InputWorker::with_factory(DesktopRect::new(0,0,640,480).unwrap(),||Ok(Box::new(Unsupported))).await.unwrap();
        worker.request(true);assert!(worker.push(InputCommand::Key{usage:4,pressed:true}));
        wait(||worker.state.errors.load(Ordering::Acquire)==1).await;
        assert!(worker.available());assert!(worker.push(InputCommand::Relative{dx:1,dy:1}));
        wait(||worker.state.applied.load(Ordering::Acquire)==1).await;worker.stop().await;
    }
    #[tokio::test]
    async fn input_ack_waits_for_the_injector_and_includes_its_processing_time() {
        struct Delayed {started:Option<oneshot::Sender<()>>,gate:Arc<(Mutex<bool>,std::sync::Condvar)>}
        impl InputInjector for Delayed {
            fn inject(&mut self,_:uu_input::InputEvent)->std::result::Result<(),uu_input::InputError> {
                if let Some(started)=self.started.take(){let _=started.send(());}
                let (lock,signal)=&*self.gate;let mut ready=lock.lock().unwrap();
                while !*ready {ready=signal.wait(ready).unwrap();}Ok(())
            }
            fn release_all(&mut self)->std::result::Result<(),uu_input::InputError>{Ok(())}
        }
        let gate=Arc::new((Mutex::new(false),std::sync::Condvar::new()));
        let wait_gate=gate.clone();let (started,entered)=oneshot::channel();
        let worker=InputWorker::with_factory(DesktopRect::new(0,0,640,480).unwrap(),move||Ok(Box::new(Delayed{started:Some(started),gate:wait_gate}))).await.unwrap();
        worker.request(true);let (reply,mut applied)=oneshot::channel();
        let before=worker.state.timing.video_e2e.input_clock_stamp().unwrap();
        assert!(worker.push_with_ack(InputCommand::Key{usage:4,pressed:true},Some(reply)));
        entered.await.unwrap();
        let early=timeout(Duration::from_millis(20),&mut applied).await;
        *gate.0.lock().unwrap()=true;gate.1.notify_all();
        assert!(early.is_err(),"queuing is not an injection acknowledgement");
        let result=applied.await.unwrap();assert!(result.inject_us>=15_000);
        let injected=result.injected.unwrap();
        let after=worker.state.timing.video_e2e.input_clock_stamp().unwrap();
        assert_eq!((before.epoch,before.frequency_hz),(injected.epoch,injected.frequency_hz));
        assert!(before.ticks<=injected.ticks && injected.ticks<=after.ticks);
        assert_eq!(worker.state.timing.snapshot().input.unwrap().samples,1);
        worker.stop().await;
    }
    #[tokio::test]
    async fn browser_text_obeys_negotiation_keyboard_permission_and_input_lease() {
        struct TextFixture(Arc<Mutex<Vec<String>>>);
        impl InputInjector for TextFixture {
            fn inject(&mut self, _: uu_input::InputEvent) -> Result<(), uu_input::InputError> { Ok(()) }
            fn release_all(&mut self) -> Result<(), uu_input::InputError> { Ok(()) }
            fn supports_text(&self) -> bool { true }
            fn text(&mut self, value: &str) -> Result<(), uu_input::InputError> {
                self.0.lock().unwrap().push(value.into());
                Ok(())
            }
        }
        let texts = Arc::new(Mutex::new(Vec::new()));
        let controls = HostControl::with_injector(true,
            Some(uu_capture::DesktopRect { x: 0, y: 0, width: 640, height: 480 }),
            None, Some(Box::new(TextFixture(texts.clone()))), Arc::default()).await;
        controls.set_permissions(crate::device_trust::Permissions::CONTROL);
        assert!(controls.negotiate_web_text(true));
        assert!(!controls.submit_web_text("未获输入"));
        let worker = controls.worker.as_ref().unwrap();
        worker.request(true);
        wait_for_grant(worker).await;
        assert!(!controls.negotiate_web_text(false));
        assert!(!controls.submit_web_text("未协商"));
        assert!(controls.negotiate_web_text(true));
        assert!(!controls.submit_web_text("控制\0字符"));
        assert!(controls.submit_web_text("你好，屏幕"));
        wait(|| !texts.lock().unwrap().is_empty()).await;
        controls.set_permissions(crate::device_trust::Permissions::VIEW);
        assert!(!controls.submit_web_text("已撤权"));
        controls.stop().await;
        assert_eq!(*texts.lock().unwrap(), ["你好，屏幕"]);
    }

    #[tokio::test]
    async fn input_requires_a_grant_and_is_released_on_lease_expiry_and_shutdown() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let releases = Arc::new(AtomicU64::new(0));
        let (recorded, released) = (events.clone(), releases.clone());
        let worker =
            InputWorker::with_factory(DesktopRect::new(0, 0, 1280, 720).unwrap(), move || {
                Ok(Box::new(Fixture {
                    events: recorded,
                    releases: released,
                }))
            })
            .await
            .unwrap();
        let command = InputCommand::Key {
            usage: 4,
            pressed: true,
        };
        assert!(!worker.push(command));
        assert!(events.lock().unwrap().is_empty());
        worker.request(true);
        assert!(worker.push(command));
        wait(|| worker.state.applied.load(Ordering::Acquire) == 1).await;
        let before = releases.load(Ordering::Acquire);
        *worker.state.seen.lock().unwrap() = Instant::now() - LEASE - Duration::from_secs(1);
        wait(|| {
            !worker.state.enabled.load(Ordering::Acquire)
                && releases.load(Ordering::Acquire) > before
        })
        .await;
        assert!(!worker.push(command));
        worker.request(true);
        assert!(worker.push(command));
        wait(|| worker.state.applied.load(Ordering::Acquire) == 2).await;
        let before = releases.load(Ordering::Acquire);
        worker.stop().await;
        assert!(!worker.available());
        assert!(releases.load(Ordering::Acquire) > before);
        assert!(!worker.push(command));
        worker.stop().await;
    }
    #[tokio::test]
    async fn keyboard_mouse_and_gamepad_grants_are_enforced_before_dispatch() {
        let events=Arc::new(Mutex::new(Vec::new()));
        let releases=Arc::new(AtomicU64::new(0));
        let recorded=events.clone();let released=releases.clone();
        let worker=InputWorker::with_factory(DesktopRect::new(0,0,640,480).unwrap(),move||Ok(Box::new(Fixture{events:recorded,releases:released}))).await.unwrap();
        worker.state.allowed.store(1,Ordering::Release);
        worker.request(true);
        assert!(worker.push(InputCommand::Key{usage:4,pressed:true}));
        assert!(!worker.push(InputCommand::Relative{dx:1,dy:1}));
        let mut pads=[None;uu_input::gamepad::SLOTS];pads[0]=Some(Default::default());
        worker.gamepads(pads,worker.state.epoch.load(Ordering::Acquire));
        assert!(worker.state.gamepads.lock().unwrap().is_none());
        wait(||worker.state.applied.load(Ordering::Acquire)==1).await;
        assert_eq!(events.lock().unwrap().len(),1);
        worker.state.allowed.store(2,Ordering::Release);
        assert!(!worker.push(InputCommand::Key{usage:4,pressed:true}));
        assert!(worker.push(InputCommand::Relative{dx:1,dy:1}));
        assert!(worker.push(InputCommand::ReleaseAll{}));
        wait(||worker.state.applied.load(Ordering::Acquire)==3).await;
        worker.stop().await;
        assert!(releases.load(Ordering::Acquire)>0);
    }
    #[tokio::test(flavor="multi_thread",worker_threads=2)]
    async fn another_viewer_cannot_inject_until_the_previous_owners_os_release_finishes() {
        struct BlockingRelease { entered: Option<oneshot::Sender<()>>, gate: Arc<(Mutex<bool>,std::sync::Condvar)>, armed: Arc<AtomicBool> }
        impl InputInjector for BlockingRelease {
            fn inject(&mut self,_:uu_input::InputEvent)->std::result::Result<(),uu_input::InputError>{self.armed.store(true,Ordering::Release);Ok(())}
            fn release_all(&mut self)->std::result::Result<(),uu_input::InputError>{
                if self.armed.swap(false,Ordering::AcqRel) {
                    if let Some(entered)=self.entered.take(){let _=entered.send(());}
                    let mut ready=self.gate.0.lock().unwrap();while !*ready {ready=self.gate.1.wait(ready).unwrap();}
                }Ok(())
            }
        }
        let authority=Arc::new(crate::input_ownership::Authority::default());
        let gate=Arc::new((Mutex::new(false),std::sync::Condvar::new()));
        let armed=Arc::new(AtomicBool::new(false));let state=armed.clone();let block=gate.clone();let (entered,wait_release)=oneshot::channel();
        let rect=DesktopRect::new(0,0,640,480).unwrap();
        let a=InputWorker::with_timing_factory(rect,move||Ok(Box::new(BlockingRelease{entered:Some(entered),gate:block,armed})),Arc::default(),authority.clone()).await.unwrap();
        let b=InputWorker::with_timing_factory(rect,||Ok(Box::new(Fixture{events:Arc::default(),releases:Arc::default()})),Arc::default(),authority).await.unwrap();
        a.request(true);assert!(a.push(InputCommand::Key{usage:4,pressed:true}));wait(||state.load(Ordering::Acquire)).await;
        b.request(true);
        let (ack,blocked)=oneshot::channel();assert!(b.push_with_ack(InputCommand::Relative{dx:1,dy:1},Some(ack)));
        assert!(blocked.await.is_err());
        a.request(false);wait_release.await.unwrap();
        let (ack,blocked)=oneshot::channel();assert!(b.push_with_ack(InputCommand::Relative{dx:1,dy:1},Some(ack)));
        let blocked=blocked.await.is_err();
        *gate.0.lock().unwrap()=true;gate.1.notify_all();
        assert!(blocked,"ownership must outlive OS release");
        wait(||a.state.ownership.lock().unwrap().is_none()).await;
        wait_for_grant(&b).await;assert!(b.push(InputCommand::Key{usage:4,pressed:true}));
        wait(||b.state.applied.load(Ordering::Acquire)==1).await;
        a.stop().await;
        assert!(b.state.enabled.load(Ordering::Acquire),"old owner cleanup cannot disable the new owner");
        b.stop().await;
    }
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    async fn encrypted_gamepad_snapshots_share_control_focus_but_not_the_reliable_key_queue(){
        encrypted_gamepad_snapshots(false).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mode_renewal_uses_the_existing_control_confirmation() {
        use crate::native_displays::{Host, MODE_RENEWAL_REQUEST};
        use crate::native_media::NativePeer;

        let host = HostControl::with_injector(false, None, None, None, Arc::default()).await;
        let displays = Arc::new(Host::default());
        host.set_displays(Some(displays.clone()));
        let ip = "127.0.0.1".parse().unwrap();
        let mut server = NativePeer::new(ip, None, true).await.unwrap();
        let mut client = NativePeer::new(ip, None, false).await.unwrap();
        host.attach(&server.pc, server.tasks.clone());
        let channel = client.pc.create_data_channel("eclipse-control-v1", None).await.unwrap();
        let stats = Arc::new(MediaStats::default());
        stats.native_displays.allow_mode_renewal(true);
        let controls = ViewerControl::new(channel, stats.clone(), None);
        server.remote(client.description(true).await.unwrap(), ip).await.unwrap();
        client.remote(server.description(false).await.unwrap(), ip).await.unwrap();
        let (a, b) = tokio::join!(client.connected(), server.connected());
        a.unwrap();
        b.unwrap();
        wait(|| host.control_channel.lock().unwrap().upgrade()
            .is_some_and(|channel| channel.ready_state() == RTCDataChannelState::Open)).await;
        host.request_mode_renewal(&displays).await.unwrap();
        timeout(Duration::from_secs(3), stats.native_displays.changed.notified()).await.unwrap();
        assert_eq!(stats.native_displays.take_switch(), Some(MODE_RENEWAL_REQUEST));
        assert!(!displays.switching());
        send(&controls.channel, Packet::ApplyDisplay { request: 7 }).await.unwrap();
        assert!(timeout(Duration::from_millis(50), displays.changed.notified()).await.is_err());
        send(&controls.channel, Packet::ApplyDisplay { request: MODE_RENEWAL_REQUEST }).await.unwrap();
        timeout(Duration::from_secs(3), displays.changed.notified()).await.unwrap();
        assert!(displays.switching());
        client.close().await;
        server.close().await;
    }
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    async fn typed_gamepad_snapshots_preserve_xbox_identity_and_control_generations(){
        encrypted_gamepad_snapshots(true).await;
    }
    async fn encrypted_gamepad_snapshots(typed:bool){
        use crate::native_media::NativePeer;
        use uu_input::gamepad::{Snapshot,VirtualGamepads};
        struct Pads(Arc<Mutex<Vec<Snapshot>>>);
        impl VirtualGamepads for Pads {
            fn update(&mut self,state:&Snapshot)->std::result::Result<(),uu_input::InputError>{self.0.lock().unwrap().push(*state);Ok(())}
            fn reset(&mut self)->std::result::Result<(),uu_input::InputError>{self.0.lock().unwrap().push([None;4]);Ok(())}
        }
        let host=HostControl::with_injector(true,Some(uu_capture::DesktopRect{x:0,y:0,width:640,height:480}),None,
            Some(Box::new(Fixture{events:Arc::default(),releases:Arc::default()})),Arc::default()).await;
        host.gamepad_types(typed);
        let label=if typed{crate::native_gamepad::LABEL_V2}else{crate::native_gamepad::LABEL};
        let version=if typed{2}else{1};
        let input_worker=host.worker.as_ref().unwrap();let weak=Arc::downgrade(&input_worker.state);
        let events=Arc::new(Mutex::new(Vec::new()));let record=events.clone();
        *input_worker.state.gamepads.lock().unwrap()=Some(crate::native_gamepad::Worker::with_factory(Arc::new(move||weak.upgrade().map_or((0,false),|s|(s.epoch.load(Ordering::Acquire),s.enabled.load(Ordering::Acquire)&&!s.stop.load(Ordering::Acquire)&&s.applied_epoch.load(Ordering::Acquire)==s.epoch.load(Ordering::Acquire)))),Box::new(move||Ok(Box::new(Pads(record.clone()))))).unwrap());
        let ip="127.0.0.1".parse().unwrap();let mut server=NativePeer::new(ip,None,true).await.unwrap();let mut client=NativePeer::new(ip,None,false).await.unwrap();host.attach(&server.pc,server.tasks.clone());
        let channel=client.pc.create_data_channel("eclipse-control-v1",None).await.unwrap();
        let pad_channel=client.pc.create_data_channel(label,Some(webrtc::data_channel::data_channel_init::RTCDataChannelInit{ordered:Some(false),max_packet_life_time:Some(crate::native_gamepad::LIFETIME_MS),..Default::default()})).await.unwrap();
        let (input,receiver)=crate::native_input::channel(true);let stats=Arc::new(MediaStats::default());
        let pad_viewer=crate::native_gamepad::Viewer::start(pad_channel.clone(),stats.clone(),receiver.gamepads.clone(),receiver.requested.clone(),receiver.epoch.clone());
        let mut controls=ViewerControl::new(channel,stats.clone(),Some(receiver));
        server.remote(client.description(true).await.unwrap(),ip).await.unwrap();client.remote(server.description(false).await.unwrap(),ip).await.unwrap();
        let (a,b)=tokio::join!(client.connected(),server.connected());a.unwrap();b.unwrap();
        let controlling=tokio::spawn(async move{controls.run(false).await});
        wait(||stats.capabilities.allows(Capability::Input)).await;
        let mut state=[None;4];state[0]=Some(uu_input::gamepad::State{kind:if typed{uu_input::gamepad::Kind::Xbox360}else{Default::default()},buttons:1,timestamp_us:10000,gyro:Some([0.2,0.3,-0.4]),..Default::default()});
        input.send(InputCommand::Key{usage:4,pressed:true}).unwrap();wait(||host.counters().0>0).await;
        timeout(Duration::from_secs(3),async {loop{input.gamepads(state);if events.lock().unwrap().last()==Some(&state){break;}tokio::time::sleep(Duration::from_millis(8)).await;}}).await.expect("latest snapshots must arrive over the unreliable channel");
        let previous_generation=input_worker.state.epoch.load(Ordering::Acquire);
        input.set_enabled(false);wait(||!input_worker.state.enabled.load(Ordering::Acquire)).await;
        wait(||events.lock().unwrap().last()==Some(&[None;4])).await;
        let count=events.lock().unwrap().iter().filter(|s|s.iter().any(Option::is_some)).count();
        input.gamepads(state);tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(events.lock().unwrap().iter().filter(|s|s.iter().any(Option::is_some)).count(),count);
        input.set_enabled(true);wait(||stats.capabilities.allows(Capability::Input)).await;
        let applied=host.counters().0;input.send(InputCommand::Key{usage:4,pressed:false}).unwrap();wait(||host.counters().0>applied).await;
        state[0].as_mut().unwrap().buttons=2;
        timeout(Duration::from_secs(3),async{loop{input.gamepads(state);if events.lock().unwrap().last()==Some(&state){break;}tokio::time::sleep(Duration::from_millis(8)).await;}}).await.unwrap();
        drop(pad_viewer);
        let packet=|sequence,generation,state|serde_json::to_vec(&crate::native_gamepad::Packet::State{version,sequence,generation,state}).unwrap().into();
        let generation=input_worker.state.epoch.load(Ordering::Acquire);assert!(generation>previous_generation);
        state[0].as_mut().unwrap().buttons=4;
        timeout(Duration::from_secs(3),async{loop{pad_channel.send(&packet(100,generation,state)).await.unwrap();if events.lock().unwrap().last()==Some(&state){break;}tokio::time::sleep(Duration::from_millis(8)).await;}}).await.unwrap();
        let mut stale=state;stale[0].as_mut().unwrap().buttons=8;pad_channel.send(&packet(99,generation,stale)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;assert!(!events.lock().unwrap().iter().any(|s|*s==stale));
        pad_channel.send(&packet(200,previous_generation,stale)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;assert!(!events.lock().unwrap().iter().any(|s|*s==stale),"newer sequence cannot revive input from a previous focus generation");
        state[0].as_mut().unwrap().buttons=16;
        timeout(Duration::from_secs(3),async{loop{pad_channel.send(&packet(201,generation,state)).await.unwrap();if events.lock().unwrap().last()==Some(&state){break;}tokio::time::sleep(Duration::from_millis(8)).await;}}).await.unwrap();
        wait(||events.lock().unwrap().last()==Some(&[None;4])).await;
        host.stop().await;client.close().await;server.close().await;controlling.abort();let _=controlling.await;
    }
    #[tokio::test]
    async fn missing_host_permission_or_capture_geometry_never_opens_an_injector() {
        let rect = uu_capture::DesktopRect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        assert!(HostControl::new(false, Some(rect), None)
            .await
            .worker
            .is_none());
        assert!(HostControl::new(true, None, None).await.worker.is_none());
    }
    #[tokio::test]
    async fn session_permissions_are_a_ceiling_and_release_then_restore_client_input() {
        let releases=Arc::new(AtomicU64::new(0));let observed=releases.clone();
        let host=HostControl::with_injector(true,Some(uu_capture::DesktopRect{x:0,y:0,width:640,height:480}),None,
            Some(Box::new(Fixture{events:Arc::default(),releases:observed})),Arc::default()).await;
        let keyboard_only=crate::device_trust::InputPermissions{keyboard:true,mouse:false,gamepad:false};
        host.client_input_requested.store(true,Ordering::Release);
        host.set_permissions(crate::device_trust::Permissions::CONTROL.with_input_permissions(keyboard_only));
        let worker=host.worker.as_ref().unwrap();
        wait(||worker.state.enabled.load(Ordering::Acquire)).await;
        assert_eq!(host.input_permissions(),keyboard_only);
        assert!(host.set_input_permissions(crate::device_trust::InputPermissions::ALL).is_err(),"session controls cannot exceed the device grant");
        assert!(worker.push(InputCommand::Key{usage:4,pressed:true}));
        wait(||worker.state.applied.load(Ordering::Acquire)>0).await;
        assert!(host.set_input_permissions(crate::device_trust::InputPermissions::NONE).is_ok());
        wait(||releases.load(Ordering::Acquire)>0).await;
        wait(||!worker.state.enabled.load(Ordering::Acquire)).await;
        assert!(host.set_input_permissions(keyboard_only).is_ok());
        wait(||worker.state.enabled.load(Ordering::Acquire)).await;
        host.stop().await;
    }

    #[tokio::test]
    async fn workstation_lock_requires_live_keyboard_permission_not_just_a_device_grant() {
        use crate::{device_trust::{InputPermissions,Permissions},shared_host::SessionGate};
        struct Desktop(AtomicU64);
        impl crate::host_lock::Backend for Desktop {
            fn desktop(&self)->Result<crate::host_lock::Desktop>{Ok(crate::host_lock::Desktop{session:1,logon:1,locked:false})}
            fn lock(&self,_:crate::host_lock::Desktop)->Result<()>{self.0.fetch_add(1,Ordering::Relaxed);Ok(())}
        }
        let gate=Arc::new(SessionGate::default());let backend=Arc::new(Desktop(AtomicU64::new(0)));
        gate.desktop.enable(backend.clone(),crate::host_lock::Policy::Restore);
        let lease=gate.claim("viewer").unwrap();gate.connected(lease.id());
        let host=HostControl::with_injector(true,Some(uu_capture::DesktopRect{x:0,y:0,width:640,height:480}),None,
            Some(Box::new(Fixture{events:Arc::default(),releases:Arc::default()})),gate.input.clone()).await;
        host.set_permissions(Permissions::CONTROL);gate.attach_control(lease.id(),host.clone());
        gate.set_session_input(lease.id(),InputPermissions::NONE).unwrap();
        assert!(!gate.desktop_status(Some(lease.id())).unwrap().can_lock);
        assert!(gate.lock_desktop(Some(lease.id())).is_err());assert_eq!(backend.0.load(Ordering::Relaxed),0);
        gate.set_session_input(lease.id(),InputPermissions{keyboard:true,..Default::default()}).unwrap();
        assert!(gate.desktop_status(Some(lease.id())).unwrap().can_lock);
        gate.lock_desktop(Some(lease.id())).unwrap();assert_eq!(backend.0.load(Ordering::Relaxed),1);
        gate.set_session_input(lease.id(),InputPermissions::NONE).unwrap();assert!(gate.lock_desktop(Some(lease.id())).is_err());
        host.stop().await;
    }
    #[tokio::test]
    async fn stream_center_requires_live_authority_and_a_host_selected_file() {
        use crate::{
            device_auth::PairingControl, device_book::Store, device_trust::{Permissions,TrustStore},
            host_admin::{center::Command,InputDevice,Request,Response,Service},
            shared_host::{Access,SessionContext,SessionGate},
        };
        let dir = tempfile::tempdir().unwrap();
        let trust = TrustStore::open(dir.path().join("host")).unwrap();
        let client = TrustStore::open(dir.path().join("client")).unwrap().card("Manager");
        let other = TrustStore::open(dir.path().join("other")).unwrap().card("Player");
        trust.authorize(client.clone(), Permissions::CONTROL).unwrap();
        trust.authorize(other.clone(), Permissions::CONTROL).unwrap();
        let gate = Arc::new(SessionGate::default());
        let access = Arc::new(Access {
            store:trust.clone(), name:"Host".into(), sessions:gate.clone(),
            pairing:Arc::new(PairingControl::new(mpsc::unbounded_channel().0)),
        });
        let admin = Arc::new(Service::new(Store::open(dir.path().join("host")).unwrap(), Default::default(), || Ok(())));
        *gate.administration.lock().unwrap() = Some(admin.clone());
        let first = access.claim(&client.id()).unwrap();
        let second = access.claim(&other.id()).unwrap();
        let make = || HostControl::with_injector(true,
            Some(uu_capture::DesktopRect { x: 0, y: 0, width: 640, height: 480 }), None,
            Some(Box::new(Fixture { events: Arc::default(), releases: Arc::default() })), gate.input.clone());
        let a = make().await;
        let b = make().await;
        for (lease, control) in [(&first, &a), (&second, &b)] {
            control.set_permissions(Permissions::CONTROL);
            gate.attach_control(lease.id(),control.clone());
            gate.connected(lease.id());
        }
        let context = SessionContext { access:access.clone(), peer:client.id(), permissions:Permissions::CONTROL,
            session_id:Some(first.id().to_owned()), browser_share:None };
        let run = |command| admin.stream_center(&context, &a, command);
        let Response::StreamCenter{view} = run(Command::Inspect).unwrap() else { panic!() };
        assert!(view.can_manage && view.can_send);
        assert_eq!(view.center.sessions.len(),2);
        assert!(admin.stream_center(&context, &b, Command::Inspect).is_err());
        let wrong = SessionContext {permissions: Permissions::VIEW, ..context.clone()};
        let Response::StreamCenter{view} = admin.stream_center(&wrong,&a,Command::Inspect).unwrap() else { panic!() };
        assert!(!view.can_manage && view.center.sessions.len()==1);
        assert!(admin.stream_center(&wrong,&a,Command::AllViewOnly).is_err());
        let collaborate = || Command::Collaboration {session:first.id().into(),enabled:true};
        assert!(admin.stream_center(&wrong,&a,collaborate()).is_err());
        assert!(run(collaborate()).is_err(), "old clients do not announce pointer support");
        // Exercise an actual client -> host mutation and the returned view
        // on an encrypted data channel, with no desktop or physical inputs.
        a.set_session(Some(context.clone()));
        let ip = "127.0.0.1".parse().unwrap();
        let mut host = crate::native_media::NativePeer::new(ip,None,true).await.unwrap();
        let mut viewer = crate::native_media::NativePeer::new(ip,None,false).await.unwrap();
        a.attach(&host.pc, host.tasks.clone());
        let channel = viewer.pc.create_data_channel("eclipse-control-v1", None).await.unwrap();
        let stats = Arc::new(MediaStats::default());
        let mut endpoint = ViewerControl::new(channel,stats.clone(),None);
        host.remote(viewer.description(true).await.unwrap(),ip).await.unwrap();
        viewer.remote(host.description(false).await.unwrap(),ip).await.unwrap();
        tokio::try_join!(host.connected(),viewer.connected()).unwrap();
        let sender = tokio::spawn(async move {endpoint.run(false).await});
        wait(||stats.host_admin.center.supported()).await;
        wait(||a.viewer_collaboration()).await;
        let request = stats.host_admin.request_center(collaborate()).unwrap();
        let view = timeout(Duration::from_secs(3), request).await.unwrap().unwrap().unwrap();
        let selected = view.center.sessions.iter().find(|s|s.id==first.id()).unwrap().control.as_ref().unwrap();
        assert_eq!(selected.collaboration, Some(Collaboration::On));
        assert!(b.collaboration().is_none());
        wait(||*stats.collaboration.lock().unwrap() == Collaboration::On).await;
        let legacy = admin.execute_local_manager(&access, Request::SessionCenter).unwrap();
        assert!(!serde_json::to_string(&legacy).unwrap().contains("collaboration"));
        admin.execute_local_manager(&access,Request::Collaboration {session:first.id().into(),enabled:false}).unwrap();
        wait(||*stats.collaboration.lock().unwrap() == Collaboration::Off).await;
        let update=stats.host_admin.request_center(Command::Input {
            session:second.id().into(),device:InputDevice::Keyboard,enabled:false
        }).unwrap();
        let changed=timeout(Duration::from_secs(3), update).await.unwrap().unwrap().unwrap();
        assert!(changed.can_manage);
        assert!(!changed.center.sessions.iter().find(|row|row.id==second.id())
            .unwrap().control.as_ref().unwrap().input.keyboard);

        assert!(!b.input_permissions().keyboard && b.input_permissions().mouse && a.input_permissions().keyboard);
        let (send,mut files)=mpsc::unbounded_channel();
        *b.file_transfer_push.lock().unwrap()=Some(send);
        let choose = || Command::Pick { session:second.id().into(), folder:false };
        assert!(run(choose()).is_err(), "without a local UI no picker can be promised");
        assert!(admin.take_picker(&access).is_none());
        run(choose()).unwrap();
        let dialog=admin.take_picker(&access).unwrap();
        assert_eq!(dialog.recipient,"Player");
        assert!(admin.take_picker(&access).is_none());
        assert!(run(choose()).is_err());
        let file=dir.path().join("picked.txt");
        std::fs::write(&file,b"picked by owner").unwrap();
        let selected=Request::PickedFiles{id:dialog.id, paths:vec![file]};
        assert!(admin.execute(&context,selected.clone()).is_err());
        admin.execute_local_manager(&access,selected.clone()).unwrap();
        assert!(admin.execute_local_manager(&access,selected).is_err());
        assert!(matches!(timeout(Duration::from_secs(2),files.recv()).await.unwrap(),
            Some(crate::file_transfer::HostPushJob::Files(items)) if items.len()==1));
        run(Command::GameRoom {enabled:true}).unwrap();
        let guest=access.claim(&other.id()).unwrap();
        let guest_control=make().await;
        guest_control.set_permissions(Permissions::CONTROL);
        gate.attach_control(guest.id(),guest_control.clone());gate.connected(guest.id());
        gate.set_session_input(guest.id(),crate::device_trust::InputPermissions::ALL).unwrap();
        let guest_context=SessionContext{session_id:Some(guest.id().into()),peer:other.id(),..context.clone()};
        assert!(admin.stream_center(&guest_context,&guest_control,Command::AllViewOnly).is_err());
        run(Command::Disconnect{session:second.id().into()}).unwrap();
        assert!(*guest.stopped().borrow() && *second.stopped().borrow());
        run(Command::AllViewOnly).unwrap();
        assert!(run(Command::Input{session:first.id().into(),device:InputDevice::Keyboard,enabled:true}).is_err());
        trust.revoke(&client.id()).unwrap();
        assert!(run(Command::Inspect).is_err());
        viewer.close().await;
        host.close().await;
        sender.abort();
        let _ = sender.await;
        a.stop().await;b.stop().await;guest_control.stop().await;
    }

    #[tokio::test]
    async fn control_recovery_keeps_separate_pointer_only_while_authorized() {
        use crate::device_trust::{InputPermissions, Permissions};
        let gate = Arc::new(crate::shared_host::SessionGate::default());
        let lease = gate.claim("viewer").unwrap();
        let make = async || {
            let control = HostControl::with_injector(true,
                Some(uu_capture::DesktopRect { x: 0, y: 0, width: 640, height: 480 }), None,
                Some(Box::new(Fixture { events: Arc::default(), releases: Arc::default() })), gate.input.clone()).await;
            control.set_permissions(Permissions::CONTROL);
            control.viewer_collaboration.store(true, Ordering::Release);
            gate.attach_control(lease.id(), control.clone());
            control
        };
        let first = make().await;
        first.set_collaboration(true).unwrap();
        first.renewing_control.store(true, Ordering::Release);
        first.stop().await;
        let next = make().await;
        assert_eq!(next.collaboration(), Some(Collaboration::On));
        gate.set_session_input(lease.id(), InputPermissions::NONE).unwrap();
        next.renewing_control.store(true, Ordering::Release);
        next.stop().await;
        let last = make().await;
        assert_eq!(last.input_permissions(), InputPermissions::NONE);
        assert_eq!(last.collaboration(), None);
        last.stop().await;
    }

    #[tokio::test]
    async fn client_controls_cover_its_screens_only_and_keep_each_ceiling() {
        use crate::{device_trust::{InputPermissions as Input, Permissions}, host_admin::InputDevice, shared_host::SessionGate};
        let gate = Arc::new(SessionGate::default());
        let a = gate.claim_named("a", "Same name").unwrap();
        let b = gate.claim_named("a", "Same name").unwrap();
        let other = gate.claim_named("b", "Same name").unwrap();
        let make = || HostControl::with_injector(true,
            Some(uu_capture::DesktopRect { x: 0, y: 0, width: 640, height: 480 }), None,
            Some(Box::new(Fixture { events: Arc::default(), releases: Arc::default() })), gate.input.clone());
        let first = make().await;
        let second = make().await;
        let third = make().await;
        first.set_permissions(Permissions::CONTROL);
        second.set_permissions(Permissions::CONTROL.with_input_permissions(Input { gamepad: false, ..Input::ALL }));
        third.set_permissions(Permissions::CONTROL);
        for (id, control) in [(a.id(), &first), (b.id(), &second), (other.id(), &third)] {
            gate.attach_control(id, control.clone());
        }
        gate.set_session_input(b.id(), Input { mouse: true, ..Input::NONE }).unwrap();
        gate.set_client_input(a.id(), InputDevice::Mouse, false).unwrap();
        gate.set_client_input(a.id(), InputDevice::Gamepad, true).unwrap();
        assert_eq!(first.input_permissions(), Input { mouse: false, ..Input::ALL });
        assert_eq!(second.input_permissions(), Input::NONE);
        assert_eq!(third.input_permissions(), Input::ALL);
        gate.set_client_input(b.id(), InputDevice::Keyboard, true).unwrap();
        assert_eq!(second.input_permissions(), Input { keyboard: true, ..Input::NONE });
        gate.disconnect_client(a.id()).unwrap();
        assert!(*a.stopped().borrow() && *b.stopped().borrow());
        assert!(!*other.stopped().borrow());
        let rejoined = gate.claim("a").unwrap();
        assert!(gate.disconnect_client(a.id()).is_err());
        assert!(!*rejoined.stopped().borrow());
        first.stop().await;
        second.stop().await;
        third.stop().await;
    }

    #[tokio::test]
    async fn game_room_admission_is_view_only_and_uses_the_admission_policy() {
        use crate::{device_trust::{InputPermissions, Permissions},host_input::Policy,shared_host::SessionGate};
        let gate=Arc::new(SessionGate::default());
        let before=gate.claim("first-viewer").unwrap();
        gate.configure_input_policy(Policy{game_room:true,..Default::default()});
        let guest=gate.claim("new-guest").unwrap();
        let make=||HostControl::with_injector(true,Some(uu_capture::DesktopRect{x:0,y:0,width:640,height:480}),None,
            Some(Box::new(Fixture{events:Arc::default(),releases:Arc::default()})),gate.input.clone());
        let first=make().await;first.set_permissions(Permissions::CONTROL);
        let second=make().await;second.set_permissions(Permissions::CONTROL);
        gate.attach_control(before.id(),first.clone());gate.attach_control(guest.id(),second.clone());
        assert_eq!(first.input_permissions(),InputPermissions::ALL,"enabling the room does not silently revoke an existing viewer");
        assert_eq!(second.input_permissions(),InputPermissions::NONE,"new guests must not inherit the device's input ceiling");
        assert!(second.server_managed());
        gate.set_session_input(guest.id(),InputPermissions{gamepad:true,..Default::default()}).unwrap();
        assert!(second.input_permissions().gamepad);
        assert!(!second.input_permissions().keyboard);
        let replacement=make().await;replacement.set_permissions(Permissions::CONTROL);gate.attach_control(guest.id(),replacement.clone());
        assert_eq!(replacement.input_permissions(),second.input_permissions(),"a capture or encoder epoch change must retain the host's session permissions");
        assert!(gate.guest(guest.id()));
        gate.configure_input_policy(Policy::default());
        assert!(!replacement.server_managed());
        assert!(!second.input_permissions().keyboard,"turning the room off must not escalate an existing session");
        let waiting=gate.claim("waiting").unwrap();
        gate.all_view_only().unwrap();
        let third=make().await;third.set_permissions(Permissions::CONTROL);gate.attach_control(waiting.id(),third.clone());
        assert_eq!(first.input_permissions(),InputPermissions::NONE);
        assert_eq!(third.input_permissions(),InputPermissions::NONE,"all-view-only also covers capture preparation in progress");
        first.stop().await;second.stop().await;third.stop().await;replacement.stop().await;
    }

    #[tokio::test]
    async fn host_pause_releases_keys_discards_input_and_keeps_gamepads_alive() {
        struct Pads(Arc<AtomicU64>,Arc<AtomicU64>);
        impl uu_input::gamepad::VirtualGamepads for Pads {
            fn update(&mut self,_:&uu_input::gamepad::Snapshot)->std::result::Result<(),uu_input::InputError>{self.0.fetch_add(1,Ordering::Relaxed);Ok(())}
            fn reset(&mut self)->std::result::Result<(),uu_input::InputError>{self.1.fetch_add(1,Ordering::Relaxed);Ok(())}
        }
        let events=Arc::new(Mutex::new(Vec::new()));let releases=Arc::new(AtomicU64::new(0));
        let observed=events.clone();let released=releases.clone();
        let authority=Arc::new(crate::input_ownership::Authority::default());
        let worker=InputWorker::with_timing_factory(DesktopRect::new(0,0,640,480).unwrap(),move||Ok(Box::new(Fixture{events:observed,releases:released})),Arc::default(),authority.clone()).await.unwrap();
        wait_for_grant(&worker).await;
        let updates=Arc::new(AtomicU64::new(0));let resets=Arc::new(AtomicU64::new(0));
        let sent=updates.clone();let reset=resets.clone();let weak=Arc::downgrade(&worker.state);
        let pads=crate::native_gamepad::Worker::with_factory(Arc::new(move||weak.upgrade().map_or((0,false),|state|(state.epoch.load(Ordering::Acquire),state.enabled.load(Ordering::Acquire)))),Box::new(move||Ok(Box::new(Pads(sent.clone(),reset.clone()))))).unwrap();
        *worker.state.gamepads.lock().unwrap()=Some(pads.clone());
        let mut state=uu_input::gamepad::Snapshot::default();state[0]=Some(uu_input::gamepad::State::default());
        worker.gamepads(state,worker.state.epoch.load(Ordering::Acquire));wait(||updates.load(Ordering::Acquire)>0).await;
        assert!(worker.push(InputCommand::Key{usage:4,pressed:true}));wait(||!events.lock().unwrap().is_empty()).await;
        let baseline=releases.load(Ordering::Acquire);let pad_resets=resets.load(Ordering::Acquire);
        authority.priority.pause(true);wait(||releases.load(Ordering::Acquire)>baseline).await;
        assert!(!worker.push(InputCommand::Key{usage:5,pressed:true}));
        let previous=updates.load(Ordering::Acquire);
        worker.gamepads(state,worker.state.epoch.load(Ordering::Acquire));wait(||updates.load(Ordering::Acquire)>previous).await;
        assert_eq!(resets.load(Ordering::Acquire),pad_resets,"host keyboard/mouse priority must not reset a guest's controller");
        authority.priority.pause(false);
        assert!(worker.push(InputCommand::Key{usage:6,pressed:true}));wait(||events.lock().unwrap().len()==2).await;
        assert!(events.lock().unwrap().iter().all(|event|!matches!(event,uu_input::InputEvent::Key{key,..} if key.0==5)));
        worker.stop().await;
    }

    #[tokio::test]
    async fn idle_client_handover_keeps_gamepad_generation_and_never_steals_held_keys() {
        let authority=Arc::new(crate::input_ownership::Authority::default());
        let make=||InputWorker::with_timing_factory(DesktopRect::new(0,0,640,480).unwrap(),||Ok(Box::new(Fixture{events:Arc::default(),releases:Arc::default()})),Arc::default(),authority.clone());
        let a=make().await.unwrap();let b=make().await.unwrap();
        wait_for_grant(&a).await;wait_for_grant(&b).await;
        assert!(a.keyboard_mouse_ready());assert!(b.keyboard_mouse_ready());
        assert!(a.state.ownership.lock().unwrap().is_none());
        assert!(b.state.ownership.lock().unwrap().is_none(),"opening a client does not reserve the mouse");
        assert!(b.state.enabled.load(Ordering::Acquire),"a separate gamepad session must stay active without the mouse lease");
        assert!(a.push(InputCommand::Relative{dx:1,dy:1}));wait(||a.state.applied.load(Ordering::Acquire)==1).await;
        let (ack,blocked)=oneshot::channel();assert!(b.push_with_ack(InputCommand::Relative{dx:1,dy:1},Some(ack)));
        assert!(blocked.await.is_err(),"concurrent clients must not move the mouse together");
        let generation=b.state.epoch.load(Ordering::Acquire);
        wait(||a.state.ownership.lock().unwrap().is_none()).await;
        assert!(a.state.enabled.load(Ordering::Acquire),"idle handover keeps the previous connection enabled");
        assert!(b.push(InputCommand::Key{usage:4,pressed:true}));wait(||b.state.applied.load(Ordering::Acquire)==1).await;
        b.state.ownership.lock().unwrap().as_mut().unwrap().last_activity=Instant::now()-KEYBOARD_MOUSE_IDLE-Duration::from_secs(1);
        b.wake();tokio::time::sleep(Duration::from_millis(60)).await;
        let (ack,blocked)=oneshot::channel();assert!(a.push_with_ack(InputCommand::Relative{dx:2,dy:2},Some(ack)));
        assert!(blocked.await.is_err(),"a held key keeps its original owner even without repeat events");
        assert!(b.push(InputCommand::Key{usage:4,pressed:false}));wait(||b.state.applied.load(Ordering::Acquire)==2).await;
        assert!(b.push(InputCommand::ReleaseAll{}));wait(||b.state.ownership.lock().unwrap().is_none()).await;
        assert!(a.push(InputCommand::Relative{dx:3,dy:3}));wait(||a.state.applied.load(Ordering::Acquire)==2).await;
        assert_eq!(generation,b.state.epoch.load(Ordering::Acquire),"keyboard handover must not retire the active gamepad generation");
        b.stop().await;a.stop().await;
    }
    #[tokio::test]
    async fn session_quality_failures_are_visible_and_old_receipts_cannot_replace_new_results() {
        let host=HostControl::new(false,None,None).await;
        let (runtime,changes)=crate::native_quality::Runtime::channel();host.set_quality(runtime);
        let update=crate::native_quality::Update{fps:60,bitrate_kbps:Some(18000),rate_control:None};
        host.request_quality(update).unwrap();let first=changes.recv().unwrap();
        host.request_quality(update).unwrap();let second=changes.recv().unwrap();
        second.reply.send(Ok(18000)).unwrap();
        first.reply.send(Err("old failed update".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(host.control_snapshot().quality_error.is_none());
        host.request_quality(update).unwrap();changes.recv().unwrap().reply.send(Err("encoder refused the requested frame rate".into())).unwrap();
        wait(||host.control_snapshot().quality_error.is_some()).await;
        assert_eq!(host.control_snapshot().quality_error.as_deref(),Some("encoder refused the requested frame rate"));
        host.stop().await;
    }
    #[test]
    fn control_messages_are_bounded_and_do_not_accept_interop_or_extra_commands() {
        assert!(parse(&vec![b'x'; MAX_CONTROL + 1]).is_none());
        assert!(parse(br#"{"action":"kbd_press","key":65}"#).is_none());
        assert!(parse(br#"{"type":"request_input","enabled":true,"command":"other"}"#).is_none());
        assert!(matches!(parse(br#"{"type":"server_managed","managed":true}"#),Some(Packet::ServerManaged{managed:true})));
    }
}

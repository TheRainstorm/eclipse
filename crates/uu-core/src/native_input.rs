//! Typed native input, independent of the interoperability CONTROL JSON.
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tokio::sync::{mpsc, watch};
pub use uu_input::{KeyCode, MouseButton};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputCommand {
    Absolute { x: u16, y: u16 },
    Relative { dx: i16, dy: i16 },
    Button { button: MouseButton, pressed: bool },
    Wheel { dx: i16, dy: i16 },
    Key { usage: u16, pressed: bool },
    ReleaseAll {},
}
impl InputCommand {
    pub(crate) fn validate(self) -> bool {
        match self {
            Self::Key { usage, .. } => KeyCode(usage).mapping().is_ok(),
            _ => true,
        }
    }
    pub(crate) fn event(self, rect: uu_input::DesktopRect) -> Option<uu_input::InputEvent> {
        use uu_input::InputEvent as I;
        Some(match self {
            Self::Absolute { x, y } => {
                let (x, y) = rect.point(x, y);
                I::MouseMoveAbsolute { x, y }
            }
            Self::Relative { dx, dy } => I::MouseMoveRelative {
                dx: i32::from(dx),
                dy: i32::from(dy),
            },
            Self::Button { button, pressed } => I::MouseButton { button, pressed },
            Self::Wheel { dx, dy } => I::MouseScroll {
                dx: i32::from(dx),
                dy: i32::from(dy),
            },
            Self::Key { usage, pressed } => I::Key {
                key: KeyCode(usage),
                pressed,
            },
            Self::ReleaseAll {} => return None,
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("native input queue is unavailable")]
pub struct InputQueueError;

#[derive(Clone)]
pub struct NativeInputSender {
    quality:mpsc::Sender<(u64,crate::native_quality::Update)>,
    tx: mpsc::Sender<Envelope>,
    displays:mpsc::Sender<(u64,i32)>,
    reset: watch::Sender<u64>,
    mode: watch::Sender<bool>,
    gamepads: watch::Sender<uu_input::gamepad::Snapshot>,
    pub(crate) requested: Arc<AtomicBool>,
    pub(crate) epoch: Arc<AtomicU64>,
}
pub struct NativeInputReceiver {
    quality:mpsc::Receiver<(u64,crate::native_quality::Update)>,
    pub(crate) rx: mpsc::Receiver<Envelope>,
    pending: Option<Envelope>,
    displays:mpsc::Receiver<(u64,i32)>,
    pub(crate) reset: watch::Receiver<u64>,
    pub(crate) mode: watch::Receiver<bool>,
    pub(crate) gamepads: watch::Receiver<uu_input::gamepad::Snapshot>,
    pub(crate) requested: Arc<AtomicBool>,
    pub(crate) epoch: Arc<AtomicU64>,
}
pub(crate) enum QueuedInput {
    Command(InputCommand),
    Text(zeroize::Zeroizing<String>),
}
pub(crate) struct Envelope {
    pub drag_surface: Option<uuid::Uuid>,
    pub epoch: u64,
    pub payload: QueuedInput,
    pub created:std::time::Instant,
}
/// Collapse only adjacent motion already waiting in this ordered input stream.
/// Buttons, keys, wheels, text, coordinate modes and grant epochs are barriers. No
/// timer is added: an isolated motion is sent immediately. Keep the earliest
/// timestamp for relative sums, whose displacement still includes that input.
async fn next_motion(rx: &mut mpsc::Receiver<Envelope>, pending: &mut Option<Envelope>) -> Option<Envelope> {
    let mut current = match pending.take() {Some(value)=>value,None=>rx.recv().await?};
    if !matches!(current.payload,QueuedInput::Command(InputCommand::Absolute{..}|InputCommand::Relative{..})) {return Some(current);}
    // A producer can refill the channel concurrently. Bound each drain so mode
    // and reset notifications get another select even under continuous motion.
    for _ in 0..255 {
        let Ok(next)=rx.try_recv() else {break;};
        if current.epoch==next.epoch && current.drag_surface==next.drag_surface {
            match (&current.payload,&next.payload) {
                (QueuedInput::Command(InputCommand::Absolute{..}),QueuedInput::Command(InputCommand::Absolute{..}))=>{current=next;continue;},
                (QueuedInput::Command(InputCommand::Relative{dx,dy}),QueuedInput::Command(InputCommand::Relative{dx:nx,dy:ny}))=>{
                    if let (Some(dx),Some(dy))=(dx.checked_add(*nx),dy.checked_add(*ny)) {
                        current.payload=QueuedInput::Command(InputCommand::Relative{dx,dy});
                        current.created=current.created.min(next.created);
                        continue;
                    }
                },
                _=>{},
            }
        }
        *pending=Some(next);
        break;
    }
    Some(current)
}
pub(crate) enum NextInput {
    Quality(u64,crate::native_quality::Update),
    Display(u64,i32),
    Mode(bool),
    Reset,
    Command(Envelope),
    Closed,
}
/// Protocol adapters consume the same ordered input, reset and settings stream
/// as native sessions. Wire encoding and provider-specific limits stay there.
pub enum ProtocolCommand {
    Input(InputCommand),
    Quality(u64,crate::native_quality::Update),
    Display(u64,i32),
    Mode(bool),
    Reset,
}
impl NativeInputReceiver {
    pub async fn next_protocol(&mut self)->Option<ProtocolCommand> {
        loop {
            return Some(match self.next().await {
                NextInput::Command(envelope)=>{
                    let QueuedInput::Command(command) = envelope.payload else {continue;};
                    if envelope.drag_surface.is_some() || envelope.epoch!=self.epoch.load(Ordering::Acquire)||!self.requested.load(Ordering::Acquire)||!command.validate(){continue;}
                    if envelope.created.elapsed()>std::time::Duration::from_millis(250){ProtocolCommand::Reset}else{ProtocolCommand::Input(command)}
                },
                NextInput::Quality(id,value)=>ProtocolCommand::Quality(id,value),
                NextInput::Display(id,value)=>ProtocolCommand::Display(id,value),
                NextInput::Mode(value)=>ProtocolCommand::Mode(value),
                NextInput::Reset=>ProtocolCommand::Reset,
                NextInput::Closed=>return None,
            });
        }
    }
    pub(crate) async fn next(&mut self) -> NextInput {
        tokio::select! { biased;
            mode=self.mode.changed()=>if mode.is_ok(){NextInput::Mode(*self.mode.borrow_and_update())}else{NextInput::Closed},
            reset=self.reset.changed()=>if reset.is_ok(){self.reset.borrow_and_update();NextInput::Reset}else{NextInput::Closed},
            display=self.displays.recv()=>display.map_or(NextInput::Closed,|(request,id)|NextInput::Display(request,id)),
            update=self.quality.recv()=>update.map_or(NextInput::Closed,|(request,settings)|NextInput::Quality(request,settings)),
            item=next_motion(&mut self.rx,&mut self.pending)=>item.map_or(NextInput::Closed,NextInput::Command),
        }
    }
}
pub fn channel(requested: bool) -> (NativeInputSender, NativeInputReceiver) {
    let (quality,quality_rx)=mpsc::channel(4);
    let (tx, rx) = mpsc::channel(256);
    let (displays,displays_rx)=mpsc::channel(8);
    let (reset, reset_rx) = watch::channel(0);
    let (mode, mode_rx) = watch::channel(requested);
    let (gamepads,gamepads_rx)=watch::channel([None;uu_input::gamepad::SLOTS]);
    let requested = Arc::new(AtomicBool::new(requested));
    let epoch = Arc::new(AtomicU64::new(0));
    (
        NativeInputSender {
            quality,
            tx,
            displays,
            reset,
            mode,
            gamepads,
            requested: requested.clone(),
            epoch: epoch.clone(),
        },
        NativeInputReceiver {
            pending: None,
            quality:quality_rx,
            rx,
            displays:displays_rx,
            reset: reset_rx,
            mode: mode_rx,
            gamepads: gamepads_rx,
            requested,
            epoch,
        },
    )
}
impl NativeInputSender {
    pub fn set_quality(&self,request:u64,settings:crate::native_quality::Update)->Result<(),InputQueueError> {
        settings.validate().map_err(|_|InputQueueError)?;
        self.quality.try_send((request,settings)).map_err(|_|InputQueueError)
    }
    pub fn requested(&self)->bool{self.requested.load(Ordering::Acquire)}
    /// A latest-value mailbox; high-rate sensors never occupy the key queue.
    pub fn gamepads(&self, state: uu_input::gamepad::Snapshot) {
        if state.iter().flatten().all(|s|s.valid()) {self.gamepads.send_replace(state);}
    }

    pub fn select_display(&self,request:u64,id:i32)->Result<(),InputQueueError>{
        self.release_all();
        self.displays.try_send((request,id)).map_err(|_|InputQueueError)
    }
    pub fn send(&self, command: InputCommand) -> Result<(), InputQueueError> {
        self.enqueue(QueuedInput::Command(command), None)
    }
    /// Send Unicode text in the same FIFO order as key commands (used by hosts
    /// that negotiate `x-eclipse-web-text-v1`).
    pub fn send_text(&self, text: zeroize::Zeroizing<String>) -> Result<(), InputQueueError> {
        if text.is_empty() || text.len() > 1024 || text.chars().any(char::is_control) {
            return Err(InputQueueError);
        }
        self.enqueue(QueuedInput::Text(text), None)
    }
    /// Continue a held mouse drag on another authenticated native view. Keep
    /// its position in the same FIFO as the initiating press and final lift.
    pub fn drag_absolute(&self, surface: uuid::Uuid, x: u16, y: u16) -> Result<(), InputQueueError> {
        self.enqueue(QueuedInput::Command(InputCommand::Absolute { x, y }), Some(surface))
    }
    fn enqueue(&self, payload: QueuedInput, drag_surface: Option<uuid::Uuid>) -> Result<(), InputQueueError> {
        let envelope = Envelope {
            drag_surface,
            epoch: self.epoch.load(Ordering::Acquire),
            payload,
            created:std::time::Instant::now(),
        };
        self.tx.try_send(envelope).map_err(|_| {
            self.release_all();
            InputQueueError
        })
    }
    /// Out-of-band generation reset: a full motion queue must never drop a
    /// key/button release or replay old input after focus changed.
    pub fn release_all(&self) {
        let epoch = self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        self.reset.send_replace(epoch);
    }
    pub fn set_enabled(&self, enabled: bool) {
        self.requested.store(enabled, Ordering::Release);
        self.gamepads.send_replace([None;uu_input::gamepad::SLOTS]);
        self.release_all();
        self.mode.send_replace(enabled);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn input_is(receiver:&mut NativeInputReceiver,expected:InputCommand) {
        let Some(ProtocolCommand::Input(actual))=receiver.next_protocol().await else {panic!("expected an input command");};
        assert_eq!(actual,expected);
    }
    #[tokio::test]
    async fn adjacent_absolute_motion_uses_latest_position_and_preserves_drag_edges() {
        let (sender,mut receiver)=channel(true);
        for x in 0..200 {sender.send(InputCommand::Absolute{x,y:2}).unwrap();}
        sender.send(InputCommand::Button{button:MouseButton::Left,pressed:true}).unwrap();
        for x in 200..220 {sender.send(InputCommand::Absolute{x,y:3}).unwrap();}
        sender.send(InputCommand::Key{usage:4,pressed:true}).unwrap();
        sender.send(InputCommand::Absolute{x:221,y:4}).unwrap();
        sender.send(InputCommand::Button{button:MouseButton::Left,pressed:false}).unwrap();
        let expected=[InputCommand::Absolute{x:199,y:2},InputCommand::Button{button:MouseButton::Left,pressed:true},
            InputCommand::Absolute{x:219,y:3},InputCommand::Key{usage:4,pressed:true},
            InputCommand::Absolute{x:221,y:4},InputCommand::Button{button:MouseButton::Left,pressed:false}];
        for event in expected {input_is(&mut receiver,event).await;}
    }
    #[tokio::test]
    async fn drag_surface_changes_are_barriers_and_protocol_adapters_skip_them() {
        let (sender, mut receiver) = channel(true);
        let left = uuid::Uuid::new_v4();
        let right = uuid::Uuid::new_v4();
        sender.send(InputCommand::Absolute { x: 0, y: 0 }).unwrap();
        for (surface, x) in [(left, 1), (left, 2), (right, 3), (left, 4)] {
            sender.drag_absolute(surface, x, 0).unwrap();
        }
        for (surface, x) in [(None, 0), (Some(left), 2), (Some(right), 3), (Some(left), 4)] {
            let NextInput::Command(event) = receiver.next().await else { panic!("expected motion") };
            assert_eq!(event.drag_surface, surface);
            assert!(matches!(event.payload, QueuedInput::Command(cmd) if cmd == InputCommand::Absolute { x, y: 0 }));
        }
        sender.drag_absolute(left, 5, 0).unwrap();
        sender.send(InputCommand::Button { button: MouseButton::Left, pressed: false }).unwrap();
        input_is(&mut receiver, InputCommand::Button { button: MouseButton::Left, pressed: false }).await;
    }
    #[tokio::test]
    async fn relative_motion_preserves_displacement_and_does_not_saturate() {
        let (sender,mut receiver)=channel(true);
        for command in [InputCommand::Relative{dx:30_000,dy:100},InputCommand::Relative{dx:1000,dy:-200},
            InputCommand::Relative{dx:2000,dy:0},InputCommand::Relative{dx:-100,dy:1},
            InputCommand::Wheel{dx:0,dy:120},InputCommand::Relative{dx:5,dy:0},InputCommand::Absolute{x:4,y:8}] {
            sender.send(command).unwrap();
        }
        for event in [InputCommand::Relative{dx:31_000,dy:-100},InputCommand::Relative{dx:1900,dy:1},
            InputCommand::Wheel{dx:0,dy:120},InputCommand::Relative{dx:5,dy:0},InputCommand::Absolute{x:4,y:8}] {
            input_is(&mut receiver,event).await;
        }
    }
    #[tokio::test]
    async fn grant_reset_cannot_merge_or_replay_old_motion() {
        let (sender,mut receiver)=channel(true);
        sender.send(InputCommand::Absolute{x:1,y:1}).unwrap();
        sender.release_all();
        sender.send(InputCommand::Absolute{x:2,y:2}).unwrap();
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Reset)));
        input_is(&mut receiver,InputCommand::Absolute{x:2,y:2}).await;
    }
    #[tokio::test]
    async fn buffered_barrier_survives_higher_priority_settings_and_mode_changes() {
        let (sender,mut receiver)=channel(true);
        sender.send(InputCommand::Absolute{x:1,y:1}).unwrap();
        sender.send(InputCommand::Key{usage:4,pressed:true}).unwrap();
        assert!(matches!(receiver.next().await,NextInput::Command(Envelope{payload:QueuedInput::Command(InputCommand::Absolute{..}),..})));
        sender.set_quality(7,crate::native_quality::Update{fps:60,bitrate_kbps:None,rate_control:None}).unwrap();
        assert!(matches!(receiver.next().await,NextInput::Quality(7,_)));
        input_is(&mut receiver,InputCommand::Key{usage:4,pressed:true}).await;
        sender.send(InputCommand::Absolute{x:2,y:2}).unwrap();
        sender.send(InputCommand::Key{usage:5,pressed:true}).unwrap();
        assert!(matches!(receiver.next().await,NextInput::Command(_)));
        sender.set_enabled(false);
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Mode(false))));
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Reset)));
        sender.set_enabled(true);
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Mode(true))));
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Reset)));
        sender.send(InputCommand::Key{usage:6,pressed:true}).unwrap();
        input_is(&mut receiver,InputCommand::Key{usage:6,pressed:true}).await;
    }
    #[tokio::test]
    async fn motion_timestamps_describe_the_displacement_that_is_actually_sent() {
        let (sender,mut receiver)=channel(true);
        let older=std::time::Instant::now()-std::time::Duration::from_secs(1);
        let fresh=std::time::Instant::now();
        for (command,created) in [(InputCommand::Relative{dx:1,dy:0},older),(InputCommand::Relative{dx:2,dy:0},fresh)] {
            sender.tx.try_send(Envelope{drag_surface:None,epoch:0,payload:QueuedInput::Command(command),created}).unwrap();
        }
        let relative=next_motion(&mut receiver.rx,&mut receiver.pending).await.unwrap();
        assert!(matches!(relative.payload,QueuedInput::Command(InputCommand::Relative{dx:3,dy:0})));assert_eq!(relative.created,older);
        for (command,created) in [(InputCommand::Absolute{x:1,y:0},older),(InputCommand::Absolute{x:2,y:0},fresh)] {
            sender.tx.try_send(Envelope{drag_surface:None,epoch:0,payload:QueuedInput::Command(command),created}).unwrap();
        }
        let absolute=next_motion(&mut receiver.rx,&mut receiver.pending).await.unwrap();
        assert!(matches!(absolute.payload,QueuedInput::Command(InputCommand::Absolute{x:2,y:0})));assert_eq!(absolute.created,fresh);
    }
    #[tokio::test]
    async fn protocol_adapters_share_reset_mode_and_stale_input_rules() {
        let (sender,mut receiver)=channel(true);
        sender.send(InputCommand::Key{usage:4,pressed:true}).unwrap();
        sender.set_enabled(false);
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Mode(false))));
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Reset)));
        // Old key-down cannot escape after disabling or regain ownership later.
        sender.set_enabled(true);
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Mode(true))));
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Reset)));
        sender.send(InputCommand::Key{usage:5,pressed:true}).unwrap();
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Input(InputCommand::Key{usage:5,pressed:true}))));
        sender.tx.try_send(Envelope{drag_surface:None,epoch:sender.epoch.load(Ordering::Acquire),payload:QueuedInput::Command(InputCommand::Key{usage:6,pressed:true}),created:std::time::Instant::now()-std::time::Duration::from_secs(1)}).unwrap();
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Reset)));
        sender.set_enabled(false);
        let _=receiver.next_protocol().await;let _=receiver.next_protocol().await;
        let update=crate::native_quality::Update{fps:60,bitrate_kbps:Some(8000),rate_control:None};
        sender.set_quality(7,update).unwrap();
        assert!(matches!(receiver.next_protocol().await,Some(ProtocolCommand::Quality(7,_))));
    }
    #[test]
    fn overflowing_input_invalidates_pending_actions_and_keeps_release_out_of_band() {
        let (sender, mut receiver) = channel(true);
        for _ in 0..256 {
            sender
                .send(InputCommand::Relative { dx: 1, dy: 0 })
                .unwrap();
        }
        assert!(sender.send(InputCommand::ReleaseAll {}).is_err());
        assert!(sender.requested(),"a transient queue reset must preserve control intent");
        assert_eq!(*receiver.reset.borrow_and_update(), 1);
        assert!(receiver.rx.try_recv().unwrap().epoch < receiver.epoch.load(Ordering::Acquire));
        sender.set_enabled(false);
        assert!(!receiver.requested.load(Ordering::Acquire));
        assert_eq!(*receiver.mode.borrow_and_update(), false);
    }
    #[test]
    fn native_input_is_strict_and_maps_only_into_the_selected_monitor() {
        let rect = uu_input::DesktopRect::new(-1920, 0, 1920, 1080).unwrap();
        assert_eq!(
            InputCommand::Absolute { x: 65535, y: 65535 }.event(rect),
            Some(uu_input::InputEvent::MouseMoveAbsolute { x: -1, y: 1079 })
        );
        assert!(!InputCommand::Key {
            usage: 0xffff,
            pressed: true
        }
        .validate());
        assert!(
            serde_json::from_str::<InputCommand>(r#"{"type":"absolute","x":65536,"y":0}"#).is_err()
        );
        assert!(serde_json::from_str::<InputCommand>(
            r#"{"type":"release_all","command":"arbitrary"}"#
        )
        .is_err());
    }
    #[tokio::test]
    async fn text_input_preserves_fifo_order_and_rejects_control_characters() {
        let (sender, mut receiver) = channel(true);
        assert!(sender.send_text(zeroize::Zeroizing::new(String::new())).is_err());
        assert!(sender.send_text(zeroize::Zeroizing::new("bad\npass".into())).is_err());
        assert!(sender.send_text(zeroize::Zeroizing::new("bad\0pass".into())).is_err());
        sender.send(InputCommand::Key { usage: 0x2c, pressed: true }).unwrap();
        sender.send_text(zeroize::Zeroizing::new("P@ssw0rd!中文".into())).unwrap();
        sender.send(InputCommand::Key { usage: 0x28, pressed: true }).unwrap();
        assert!(matches!(receiver.next().await, NextInput::Command(Envelope { payload: QueuedInput::Command(InputCommand::Key { usage: 0x2c, pressed: true }), .. })));
        match receiver.next().await {
            NextInput::Command(Envelope { payload: QueuedInput::Text(text), .. }) => assert_eq!(text.as_str(), "P@ssw0rd!中文"),
            _ => panic!("expected text payload"),
        }
        input_is(&mut receiver, InputCommand::Key { usage: 0x28, pressed: true }).await;
        // Protocol adapters skip native text items without failing.
        sender.send_text(zeroize::Zeroizing::new("skip-me".into())).unwrap();
        sender.send(InputCommand::Key { usage: 0x28, pressed: false }).unwrap();
        input_is(&mut receiver, InputCommand::Key { usage: 0x28, pressed: false }).await;
    }
}

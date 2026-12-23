//! Observe physical activity time and transient held state without an input log.
//! Injected events never update this clock. A visible Windows privacy curtain
//! may arm a single physical Esc gesture for local dismissal.
use std::{sync::{atomic::{AtomicU32, AtomicU64, Ordering}, OnceLock}, time::{Duration, Instant}};
#[cfg(any(windows, test))]
use std::sync::{atomic::AtomicBool, Arc, Mutex};

#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub available: bool,
    pub last: Option<Instant>,
    pub held: bool,
    pub revision: u64,
}
struct Activity {
    available: AtomicU32,
    micros: AtomicU64,
    revision: AtomicU64,
    keys: [AtomicU64; 4],
    buttons: AtomicU32,
}
impl Activity {
    const fn new() -> Self {
        Self { available: AtomicU32::new(0), micros: AtomicU64::new(0), revision: AtomicU64::new(0),
            keys: [const { AtomicU64::new(0) }; 4], buttons: AtomicU32::new(0) }
    }
    fn observe(&self, injected: bool, key: Option<(u32, bool)>, button: Option<(u32, bool)>) -> bool {
        if injected { return false; }
        let mut fresh_press = false;
        if let Some((key, down)) = key.filter(|(key, _)| *key < 256) {
            let bits = &self.keys[key as usize / 64];
            let mask = 1u64 << (key % 64);
            if down { fresh_press = bits.fetch_or(mask, Ordering::Relaxed) & mask == 0; } else { bits.fetch_and(!mask, Ordering::Relaxed); }
        }
        if let Some((mask, down)) = button {
            if down { self.buttons.fetch_or(mask, Ordering::Relaxed); } else { self.buttons.fetch_and(!mask, Ordering::Relaxed); }
        }
        let micros = origin().elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.micros.store(micros.max(1), Ordering::Release);
        self.revision.fetch_add(1, Ordering::Release);
        fresh_press
    }
    fn clear_held(&self) {
        for keys in &self.keys { keys.store(0, Ordering::Relaxed); }
        self.buttons.store(0, Ordering::Relaxed);
    }
    fn snapshot(&self) -> Snapshot {
        let micros = self.micros.load(Ordering::Acquire);
        Snapshot { available: self.available.load(Ordering::Acquire) != 0,
            last: (micros != 0).then(|| origin() + Duration::from_micros(micros)),
            held: self.buttons.load(Ordering::Relaxed) != 0 || self.keys.iter().any(|v| v.load(Ordering::Relaxed) != 0),
            revision: self.revision.load(Ordering::Acquire) }
    }
}
fn origin() -> Instant { *ORIGIN.get_or_init(Instant::now) }
static ORIGIN: OnceLock<Instant> = OnceLock::new();
static ACTIVITY: Activity = Activity::new();
pub fn snapshot() -> Snapshot { ACTIVITY.snapshot() }

#[cfg(any(windows, test))]
#[derive(Default)]
struct EscapeGate {
    armed: Mutex<Option<(Arc<AtomicBool>, u32)>>,
    swallowing: AtomicBool,
    down_before_observation: AtomicBool,
    released: std::sync::Condvar,
}
#[cfg(any(windows, test))]
impl EscapeGate {
    fn arm(&self, dismissed: Arc<AtomicBool>, thread: u32) -> bool {
        let mut slot = self.armed.lock().unwrap();
        if slot.is_some() { return false; }
        *slot = Some((dismissed, thread));
        true
    }
    fn disarm(&self, dismissed: &Arc<AtomicBool>) {
        let mut slot = self.armed.lock().unwrap();
        if slot.as_ref().is_some_and(|(active, _)| Arc::ptr_eq(active, dismissed)) { slot.take(); }
    }
    fn release(&self) -> bool {
        if !self.swallowing.swap(false, Ordering::AcqRel) { return false; }
        let _slot = self.armed.lock().unwrap();
        self.released.notify_all();
        true
    }
    /// Return the curtain worker to wake on the first down. Repeats and the
    /// matching up are consumed even after that worker has closed its window.
    fn keyboard(&self, key: u32, injected: bool, down: bool, fresh: bool) -> (bool, Option<u32>) {
        if key != 0x1b || injected { return (false, None); }
        if !down {
            self.down_before_observation.store(false, Ordering::Release);
            return (self.release(), None);
        }
        if self.swallowing.load(Ordering::Acquire) { return (true, None); }
        if fresh && !self.down_before_observation.load(Ordering::Acquire) {
            if let Some((dismissed, thread)) = self.armed.lock().unwrap().take() {
                self.swallowing.store(true, Ordering::Release);
                dismissed.store(true, Ordering::Release);
                return (true, Some(thread));
            }
        }
        (false, None)
    }
}

#[cfg(any(windows, test))]
#[derive(Default)]
struct InputBlockGate {
    armed: Mutex<Option<Arc<AtomicBool>>>,
    active: AtomicBool,
    modifiers: AtomicU32,
    swallowing_unlock: AtomicBool,
}
#[cfg(any(windows, test))]
impl InputBlockGate {
    const LCTRL: u32 = 1 << 0;
    const RCTRL: u32 = 1 << 1;
    const CTRL: u32 = 1 << 2;
    const LALT: u32 = 1 << 3;
    const RALT: u32 = 1 << 4;
    const ALT: u32 = 1 << 5;
    const CTRL_MASK: u32 = Self::LCTRL | Self::RCTRL | Self::CTRL;
    const ALT_MASK: u32 = Self::LALT | Self::RALT | Self::ALT;

    fn modifier_bit(vk: u32) -> Option<u32> {
        match vk {
            0xA2 => Some(Self::LCTRL),
            0xA3 => Some(Self::RCTRL),
            0x11 => Some(Self::CTRL),
            0xA4 => Some(Self::LALT),
            0xA5 => Some(Self::RALT),
            0x12 => Some(Self::ALT),
            _ => None,
        }
    }

    fn arm(&self, dismissed: Arc<AtomicBool>) -> bool {
        let mut slot = self.armed.lock().unwrap();
        if slot.is_some() {
            return false;
        }
        *slot = Some(dismissed);
        self.active.store(true, Ordering::Release);
        true
    }

    fn disarm(&self, dismissed: &Arc<AtomicBool>) {
        let mut slot = self.armed.lock().unwrap();
        if slot.as_ref().is_some_and(|active| Arc::ptr_eq(active, dismissed)) {
            slot.take();
            self.active.store(false, Ordering::Release);
        }
    }

    fn clear_on_unhook(&self) {
        self.modifiers.store(0, Ordering::Release);
        self.swallowing_unlock.store(false, Ordering::Release);
        if let Some(dismissed) = self.armed.lock().unwrap().take() {
            dismissed.store(true, Ordering::Release);
        }
        self.active.store(false, Ordering::Release);
    }

    /// Block physical keystrokes while armed, passing injected remote input through.
    /// Physical Ctrl+Alt+Esc always unlocks immediately and notifies the owner.
    fn keyboard(&self, vk: u32, injected: bool, down: bool) -> bool {
        if injected {
            return false;
        }
        if let Some(bit) = Self::modifier_bit(vk) {
            if down {
                self.modifiers.fetch_or(bit, Ordering::AcqRel);
            } else {
                self.modifiers.fetch_and(!bit, Ordering::AcqRel);
            }
        }
        if self.swallowing_unlock.load(Ordering::Acquire) && vk == 0x1b {
            if !down {
                self.swallowing_unlock.store(false, Ordering::Release);
            }
            return true;
        }
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        if vk == 0x1b && down {
            let mods = self.modifiers.load(Ordering::Acquire);
            if (mods & Self::CTRL_MASK) != 0 && (mods & Self::ALT_MASK) != 0 {
                if let Some(dismissed) = self.armed.lock().unwrap().take() {
                    dismissed.store(true, Ordering::Release);
                }
                self.active.store(false, Ordering::Release);
                self.swallowing_unlock.store(true, Ordering::Release);
                return true;
            }
        }
        true
    }

    fn mouse(&self, injected: bool) -> bool {
        !injected && self.active.load(Ordering::Acquire)
    }
}

#[cfg(windows)]
pub use windows::{start, Monitor, CurtainEscape, LocalInputBlock};
#[cfg(not(windows))]
pub struct Monitor;
#[cfg(not(windows))]
pub fn start() -> std::io::Result<Monitor> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "physical input observation is unavailable on this platform"))
}
#[cfg(not(windows))]
pub struct LocalInputBlock;
#[cfg(not(windows))]
impl LocalInputBlock {
    pub fn supported() -> bool { false }
    pub fn acquire() -> std::io::Result<Self> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "local physical input blocking is unavailable on this platform"))
    }
    pub fn active(&self) -> bool { false }
    pub fn dismissed_locally(&self) -> bool { false }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{io, ptr, sync::{Weak, mpsc}, thread::JoinHandle};
    use windows_sys::Win32::{Foundation::*, System::{LibraryLoader::*, Threading::GetCurrentThreadId},
        UI::{Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE}, WindowsAndMessaging::*}};

    fn escape() -> &'static EscapeGate {
        static GATE: OnceLock<EscapeGate> = OnceLock::new();
        GATE.get_or_init(Default::default)
    }
    fn input_block() -> &'static InputBlockGate {
        static GATE: OnceLock<InputBlockGate> = OnceLock::new();
        GATE.get_or_init(Default::default)
    }
    pub struct LocalInputBlock {
        dismissed: Arc<AtomicBool>,
        _monitor: Monitor,
    }
    impl LocalInputBlock {
        pub fn supported() -> bool {
            true
        }
        pub fn acquire() -> io::Result<Self> {
            let monitor = start()?;
            if !snapshot().available {
                return Err(io::Error::other("物理输入监听尚未就绪，暂无法禁用本地键鼠"));
            }
            let dismissed = Arc::new(AtomicBool::new(false));
            if !input_block().arm(dismissed.clone()) {
                return Err(io::Error::other("本地键鼠禁用已处于激活状态"));
            }
            ACTIVITY.clear_held();
            Ok(Self { dismissed, _monitor: monitor })
        }
        pub fn active(&self) -> bool {
            snapshot().available && !self.dismissed_locally()
        }
        pub fn dismissed_locally(&self) -> bool {
            self.dismissed.load(Ordering::Acquire)
        }
    }
    impl Drop for LocalInputBlock {
        fn drop(&mut self) {
            input_block().disarm(&self.dismissed);
        }
    }
    pub struct CurtainEscape { dismissed: Arc<AtomicBool>, monitor: Option<Monitor> }
    impl CurtainEscape {
        /// Arm from the visible curtain's own message-pump thread.
        pub fn arm(monitor: Monitor, dismissed: Arc<AtomicBool>) -> io::Result<Self> {
            if unsafe { GetAsyncKeyState(i32::from(VK_ESCAPE)) } >= 0 {
                escape().down_before_observation.store(false, Ordering::Release);
            }
            if !snapshot().available || !escape().arm(dismissed.clone(), unsafe { GetCurrentThreadId() }) {
                return Err(io::Error::other("physical Escape is unavailable for the privacy curtain"));
            }
            Ok(Self { dismissed, monitor: Some(monitor) })
        }
    }
    impl Drop for CurtainEscape {
        fn drop(&mut self) {
            escape().disarm(&self.dismissed);
            // An SDK host may have no other local-input monitor. Keep the hook
            // alive for the matching release without delaying curtain teardown.
            if escape().swallowing.load(Ordering::Acquire) {
                let monitor = self.monitor.take();
                let _ = std::thread::Builder::new().name("privacy Escape release".into()).spawn(move || {
                    let gate = escape();
                    drop(gate.released.wait_while(gate.armed.lock().unwrap(), |_| gate.swallowing.load(Ordering::Acquire)));
                    drop(monitor);
                });
            }
        }
    }

    struct Owner { stop: Arc<AtomicBool>, thread_id: u32, thread: Mutex<Option<JoinHandle<()>>> }
    pub struct Monitor { _owner: Arc<Owner> }
    impl Drop for Owner {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0); }
            if let Some(thread) = self.thread.get_mut().unwrap().take() { let _ = thread.join(); }
        }
    }
    unsafe extern "system" fn keyboard(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code >= 0 {
            let event = &*(data as *const KBDLLHOOKSTRUCT);
            let down = matches!(message as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let injected = event.flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED) != 0;
            if input_block().keyboard(event.vkCode, injected, down) {
                return 1;
            }
            let fresh = ACTIVITY.observe(injected, Some((event.vkCode, down)), None);
            let (consume, wake) = escape().keyboard(event.vkCode, injected, down, fresh);
            if let Some(thread) = wake { PostThreadMessageW(thread, WM_NULL, 0, 0); }
            if consume { return 1; }
        }
        CallNextHookEx(ptr::null_mut(), code, message, data)
    }
    unsafe extern "system" fn mouse(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
        if code >= 0 {
            let event = &*(data as *const MSLLHOOKSTRUCT);
            let injected = event.flags & LLMHF_INJECTED != 0;
            if input_block().mouse(injected) {
                return 1;
            }
            let button = match message as u32 {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Some((1, message as u32 == WM_LBUTTONDOWN)),
                WM_RBUTTONDOWN | WM_RBUTTONUP => Some((2, message as u32 == WM_RBUTTONDOWN)),
                WM_MBUTTONDOWN | WM_MBUTTONUP => Some((4, message as u32 == WM_MBUTTONDOWN)),
                WM_XBUTTONDOWN | WM_XBUTTONUP => Some((if event.mouseData >> 16 == 1 { 8 } else { 16 }, message as u32 == WM_XBUTTONDOWN)),
                _ => None,
            };
            ACTIVITY.observe(injected, None, button);
        }
        CallNextHookEx(ptr::null_mut(), code, message, data)
    }
    struct Hooks(HHOOK, HHOOK);
    impl Hooks {
        fn install() -> io::Result<Self> {
            unsafe {
                // This callback may live in the shared SDK DLL, rather than
                // the executable. Resolve the module from the callback itself.
                let mut module=ptr::null_mut();
                if GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS|GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                    keyboard as *const () as *const u16,&mut module)==0 {return Err(io::Error::last_os_error());}
                let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
                if keys.is_null() { return Err(io::Error::new(io::ErrorKind::Other,format!("install physical keyboard hook: {}",io::Error::last_os_error()))); }
                let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0);
                if mouse.is_null() { let error=io::Error::last_os_error();UnhookWindowsHookEx(keys); return Err(io::Error::new(io::ErrorKind::Other,format!("install physical mouse hook: {error}"))); }
                // A hold that began before the hooks were attached must first
                // be released. Its autorepeat cannot dismiss a new curtain.
                escape().down_before_observation.store(GetAsyncKeyState(i32::from(VK_ESCAPE)) < 0, Ordering::Release);
                ACTIVITY.available.fetch_add(1, Ordering::AcqRel);
                Ok(Self(keys, mouse))
            }
        }
    }
    impl Drop for Hooks {
        fn drop(&mut self) { unsafe {
            ACTIVITY.available.fetch_sub(1, Ordering::AcqRel);
            UnhookWindowsHookEx(self.0); UnhookWindowsHookEx(self.1);
            ACTIVITY.clear_held();
            escape().release();
            input_block().clear_on_unhook();
        } }
    }
    pub fn start() -> io::Result<Monitor> {
        static OWNER: OnceLock<Mutex<Weak<Owner>>> = OnceLock::new();
        let mut slot = OWNER.get_or_init(Mutex::default).lock().unwrap();
        if let Some(owner) = slot.upgrade() { return Ok(Monitor { _owner: owner }); }
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let (ready, receive) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("host-local-input".into()).spawn(move || {
            let setup = || -> io::Result<Hooks> { crate::windows_desktop::sync_observation_desktop().map_err(|e|io::Error::new(e.kind(),format!("bind observation desktop: {e}")))?; Hooks::install() };
            let mut hooks = match setup(){Ok(hooks)=>Some(hooks),Err(error)=>{tracing::warn!(%error,"physical input observer is retrying initialization");None}};
            let id = unsafe { GetCurrentThreadId() };
            let mut queued:MSG=unsafe{std::mem::zeroed()};
            unsafe{PeekMessageW(&mut queued,ptr::null_mut(),0,0,PM_NOREMOVE);}
            let timer=unsafe { SetTimer(ptr::null_mut(), 0, 250, None) };
            if timer==0{let _=ready.send(Err(io::Error::last_os_error()));return;}
            if ready.send(Ok(id)).is_err() { return; }
            let mut reported_failure=hooks.is_none();
            let mut message: MSG = unsafe { std::mem::zeroed() };
            while !stopping.load(Ordering::Acquire) && unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) } > 0 {
                if message.message == WM_TIMER && (hooks.is_none() || crate::windows_desktop::input_desktop_changed().unwrap_or(true)) {
                    // Remove hooks before changing desktop; SetThreadDesktop
                    // rejects a thread that still owns hooks on its old desktop.
                    hooks.take();
                    hooks=match setup(){
                        Ok(value)=>{tracing::info!("physical input observation ready");Some(value)},
                        Err(error)=>{if !reported_failure{tracing::warn!(%error,"physical input observation temporarily unavailable; retrying");reported_failure=true;}None},
                    };
                    if hooks.is_some(){reported_failure=false;}
                }
                unsafe { TranslateMessage(&message); DispatchMessageW(&message); }
            }
            unsafe { KillTimer(ptr::null_mut(), timer); }
            drop(hooks);
        })?;
        let thread_id = match receive.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(id)) => id,
            Ok(Err(error)) => { let _ = thread.join(); return Err(error); }
            Err(_) => { stop.store(true, Ordering::Release); return Err(io::Error::new(io::ErrorKind::TimedOut, "physical input observer did not start")); }
        };
        let owner = Arc::new(Owner { stop, thread_id, thread: Mutex::new(Some(thread)) });
        *slot = Arc::downgrade(&owner);
        Ok(Monitor { _owner: owner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn curtain_consumes_only_one_physical_escape_gesture_and_keeps_its_release() {
        let gate = EscapeGate::default();
        let (first, next) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let key = |code, injected, down, fresh| gate.keyboard(code, injected, down, fresh);
        assert_eq!(key(27, false, true, true), (false, None));
        assert!(gate.arm(first.clone(), 7));
        assert!(!gate.arm(next.clone(), 8));
        assert_eq!(key(27, false, true, false), (false, None)); // held before activation
        assert_eq!(key(27, false, false, false), (false, None));
        assert_eq!(key(65, false, true, true), (false, None));
        assert_eq!(key(27, true, true, false), (false, None));
        assert!(!first.load(Ordering::Acquire));
        assert_eq!(key(27, false, true, true), (true, Some(7)));
        assert!(first.load(Ordering::Acquire));
        assert!(gate.arm(next.clone(), 8));
        gate.disarm(&first); // an old worker cannot disarm its successor
        assert_eq!(key(27, true, false, false), (false, None));
        assert_eq!(key(27, false, true, false), (true, None));
        assert!(!next.load(Ordering::Acquire));
        assert_eq!(key(27, false, false, false), (true, None));
        assert_eq!(key(27, false, true, true), (true, Some(8)));
        gate.disarm(&next);
        assert_eq!(key(27, false, false, false), (true, None));
        assert_eq!(key(27, false, true, true), (false, None));
    }
    #[test]
    fn injected_events_do_not_extend_local_priority_and_held_state_balances() {
        let state = Activity::new();
        state.observe(true, Some((65, true)), None);
        assert_eq!(state.snapshot().revision, 0);
        assert!(!state.snapshot().held);
        state.observe(false, Some((65, true)), None);
        state.observe(false, Some((65, true)), None);
        assert!(state.snapshot().held);
        state.observe(false, Some((65, false)), None);
        assert!(!state.snapshot().held);
        state.observe(false, None, Some((1, true)));
        assert!(state.snapshot().held);
        let revision = state.snapshot().revision;
        state.observe(true, None, Some((1, false)));
        assert_eq!(state.snapshot().revision, revision);
        assert!(state.snapshot().held);
        state.observe(false, None, Some((1, false)));
        assert!(!state.snapshot().held);
        assert!(state.snapshot().last.is_some());
    }
    #[test]
    fn input_block_swallows_physical_events_allows_injected_and_unlocks_on_ctrl_alt_esc() {
        let gate = InputBlockGate::default();
        let dismissed = Arc::new(AtomicBool::new(false));
        assert!(!gate.keyboard(0x41, false, true));
        assert!(!gate.mouse(false));

        assert!(gate.arm(dismissed.clone()));
        assert!(!gate.arm(Arc::new(AtomicBool::new(false))));

        // Physical input is blocked; injected remote input passes through.
        assert!(gate.keyboard(0x41, false, true));
        assert!(gate.mouse(false));
        assert!(!gate.keyboard(0x41, true, true));
        assert!(!gate.mouse(true));

        // Bare Esc or Ctrl+Esc does not unlock; Ctrl+Alt+Esc unlocks immediately.
        assert!(gate.keyboard(0x1b, false, true));
        assert!(!dismissed.load(Ordering::Acquire));
        assert!(gate.keyboard(0xA2, false, true)); // LCtrl down
        assert!(gate.keyboard(0x1b, false, true));
        assert!(!dismissed.load(Ordering::Acquire));
        assert!(gate.keyboard(0xA4, false, true)); // LAlt down
        assert!(gate.keyboard(0x1b, false, true)); // Esc down -> unlocks & swallowed
        assert!(dismissed.load(Ordering::Acquire));

        // Matching Esc release is still swallowed, then normal input resumes.
        assert!(gate.keyboard(0x1b, false, false));
        assert!(!gate.keyboard(0x41, false, true));
        assert!(!gate.mouse(false));
    }
}

//! Ownership of native key transitions. The hook never performs network I/O.
use crate::shortcuts::Action;

pub const KEY_SLOTS: usize = 3 * 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub vk: u32,
    /// Windows make code, with 0xe0 in the high byte for extended keys.
    /// Zero denotes an event for which the source supplied no scan code.
    pub scan: u16,
}

impl Key {
    pub fn virtual_key(vk: u32) -> Self {
        Self { vk, scan: 0 }
    }

    #[cfg(any(windows, test))]
    pub fn from_window(vk: u32, bits: usize) -> Self {
        let code = (bits >> 16) as u8;
        let extended = bits & (1 << 24) != 0;
        Self {
            vk: sided_vk(vk, bits),
            scan: u16::from(code) | if code != 0 && extended { 0xe000 } else { 0 },
        }
    }

    pub fn slot(self) -> Option<usize> {
        if self.vk >= 256 { return None; }
        // A recovered modifier up can carry only its sided VK. Both kinds of
        // observation must retire the same held transition for that modifier.
        if self.scan == 0 || modifier_index(self.vk).is_some() {
            return Some(self.vk as usize);
        }
        let bank = if self.scan & 0xff00 == 0xe000 { 2 } else { 1 };
        Some(bank * 256 + usize::from(self.scan as u8))
    }
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Forward,
    Consume,
    Remote { key: Key, pressed: bool },
    Shortcut(Action),
    /// Ordered before any events accepted by the window after a native gap.
    #[cfg(any(windows, test))]
    KeyboardSourceReset,
}

#[cfg(test)]
impl Decision {
    pub fn virtual_remote(vk: u32, pressed: bool) -> Self {
        Self::Remote { key: Key::virtual_key(vk), pressed }
    }
}
/// Right Alt can be AltGr: Windows then also reports a synthetic Ctrl.
/// Reserve it for remote text input rather than local Ctrl+Alt actions.
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
pub fn shortcut_chord(ctrl: bool, alt: bool, right_alt: bool) -> bool {
    ctrl && alt && !right_alt
}

const MODIFIER_KEYS: [u32; 8] = [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0x5b, 0x5c];

pub fn modifier_index(vk: u32) -> Option<usize> {
    match vk {
        0xa0..=0xa5 => Some((vk - 0xa0) as usize),
        0x5b..=0x5c => Some((vk - 0x5b + 6) as usize),
        _ => None,
    }
}

/// Track physical modifier transitions even while capture is disabled. Windows
/// does not update GetAsyncKeyState for a key swallowed by the low-level hook.
/// Window messages query their own queue-time state; the hook keeps its own state.
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
pub struct Modifiers { down: u8 }
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
impl Modifiers {
    pub const fn new() -> Self { Self { down: 0 } }
    pub fn observe(&mut self, vk: u32, pressed: bool) {
        let Some(index) = modifier_index(vk) else { return; };
        let bit = 1 << index;
        if pressed { self.down |= bit; } else { self.down &= !bit; }
    }
    pub fn shortcut_modifiers(&self)->uu_core::hotkeys::Modifiers {uu_core::hotkeys::Modifiers {ctrl:self.down&0x0c!=0,alt:self.down&0x30!=0,shift:self.down&3!=0,meta:self.win()}}
    pub fn altgr(&self)->bool {self.down&0x20!=0}
    pub fn shortcut_chord(&self) -> bool {
        shortcut_chord(self.down & 0x0c != 0, self.down & 0x30 != 0, self.down & 0x20 != 0)
    }
    pub fn win(&self) -> bool { self.down & 0xc0 != 0 }
    pub fn any(&self) -> bool { self.down != 0 }
    #[cfg(test)]
    pub fn shift(&self) -> bool { self.down & 0x03 != 0 }
    pub fn from_key_state(mut is_down:impl FnMut(u32)->bool)->Self {
        let mut modifiers=Self::new();
        for vk in MODIFIER_KEYS {
            modifiers.observe(vk,is_down(vk));
        }
        modifiers
    }
}

/// The hook and window queue share the Windows message clock, but can process
/// events at different times. Accept a release only when it is the window's
/// latest transition for that side and falls between the hook's last
/// transition and its next event.
#[cfg(any(windows, test))]
pub struct HookModifiers {
    pub state: Modifiers,
    last_transition: [u64; 8],
}
#[cfg(any(windows, test))]
impl HookModifiers {
    pub const fn new() -> Self {
        Self { state: Modifiers::new(), last_transition: [0; 8] }
    }

    pub fn seed(&mut self, state: Modifiers, at: u64) {
        self.state = state;
        self.last_transition.fill(at);
    }

    pub fn observe(&mut self, vk: u32, pressed: bool, at: u64) {
        if let Some(index) = modifier_index(vk) {
            self.state.observe(vk, pressed);
            self.last_transition[index] = self.last_transition[index].max(at);
        }
    }

    pub fn recover_releases(
        &mut self,
        at: u64,
        mut window_transition: impl FnMut(usize) -> (u64, bool),
        mut on_release: impl FnMut(u32),
    ) {
        for (index, vk) in MODIFIER_KEYS.into_iter().enumerate() {
            if self.state.down & (1 << index) == 0 {
                continue;
            }
            let (release, pressed) = window_transition(index);
            if !pressed && release > self.last_transition[index] && release <= at {
                self.state.observe(vk, false);
                self.last_transition[index] = release;
                on_release(vk);
            }
        }
    }
}

/// The Win32 hook sees an input before the corresponding window message is
/// posted. A newer *hardware* window message proves missed delivery, not just
/// an idle keyboard. Retire one capture epoch per gap. Neither old messages
/// nor a timestamp tied with the hook can establish a discontinuity.
#[cfg(any(windows, test))]
pub struct HookContinuity {
    seen: std::sync::atomic::AtomicU64,
    gap: std::sync::atomic::AtomicU64,
}

#[cfg(any(windows, test))]
impl HookContinuity {
    pub const fn new() -> Self {
        Self { seen: std::sync::atomic::AtomicU64::new(0), gap: std::sync::atomic::AtomicU64::new(0) }
    }

    pub fn observe_hook(&self, at: u64) {
        self.seen.fetch_max(at, std::sync::atomic::Ordering::Release);
    }

    pub fn may_be_gap(&self, at: u64) -> bool {
        let seen = self.seen.load(std::sync::atomic::Ordering::Acquire);
        self.gap() < seen && seen < at
    }

    pub fn observe_missing_hook(&self, at: u64) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        self.gap.fetch_update(AcqRel, Acquire, |gap| {
            let seen = self.seen.load(Acquire);
            (gap < seen && seen < at).then_some(at)
        }).is_ok()
    }

    pub fn gap(&self) -> u64 {
        self.gap.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// In released mode, keep Win messages and their entire chord local. The
/// low-level hook owns shell suppression; captured window messages share its
/// remote ownership instead of being excluded solely because they are Win.
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
pub fn local_system_key(vk:u32,win_down:bool)->bool {win_down||matches!(vk,0x5b|0x5c)}
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
#[derive(Clone, Copy)]
pub struct WindowRoute {
    pub input: bool,
    pub foreground: bool,
    pub system_capture: bool,
    pub shortcuts: bool,
    pub nested_passthrough: bool,
}
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
pub struct Keys {
    held: [Option<Held>; KEY_SLOTS],
    bindings:uu_core::hotkeys::Bindings,
}

#[derive(Clone, Copy)]
enum Held {
    Remote(Key),
    Consumed,
}
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
impl Keys {
    pub const fn new() -> Self {
        Self { held: [None; KEY_SLOTS],bindings:uu_core::hotkeys::Bindings::new() }
    }
    pub fn down(&self, vk: usize) -> bool {
        matches!(self.held.get(vk), Some(Some(Held::Remote(_))))
    }
    /// The previous recipient releases its remote state separately. Physical
    /// repeats and releases still belong to that recipient until they unwind.
    pub fn suspend(&mut self) {
        for held in &mut self.held {
            if matches!(held, Some(Held::Remote(_))) { *held = Some(Held::Consumed); }
        }
    }
    fn remote_modifier(&self)->bool {
        MODIFIER_KEYS.into_iter().any(|vk| self.down(vk as usize))
    }
    fn consume(&mut self,key:Key,pressed:bool)->Decision {
        if let Some(slot) = key.slot() { self.held[slot] = pressed.then_some(Held::Consumed); }
        Decision::Consume
    }
    /// Some input sources deliver window messages without a low-level hook
    /// callback. Active system capture owns the whole window stream too.
    #[cfg_attr(not(any(windows,test)),allow(dead_code))]
    pub fn window_event(&mut self, vk:u32, pressed:bool, route:WindowRoute,
        modifiers:&Modifiers, already_down:bool) -> Decision
    {
        let remote = route.input && route.foreground
            && (route.system_capture || !local_system_key(vk,modifiers.win()));
        self.event_with_bindings(Key::virtual_key(vk),pressed,remote,route.shortcuts && route.foreground,
            route.nested_passthrough,modifiers.shortcut_modifiers(),modifiers.altgr(),already_down)
    }
    #[cfg(test)]
    pub fn event(
        &mut self,
        vk: u32,
        pressed: bool,
        active: bool,
        default_chord: bool,
        already_down: bool,
    ) -> Decision {
        self.event_with_shortcuts(vk, pressed, active, active, false, default_chord, already_down)
    }
    #[cfg(test)]
    pub fn event_with_shortcuts(
        &mut self,
        vk: u32,
        pressed: bool,
        remote_active: bool,
        shortcuts_active: bool,
        nested_passthrough: bool,
        default_chord: bool,
        already_down: bool,
    ) -> Decision {
        self.event_with_bindings(Key::virtual_key(vk),pressed,remote_active,shortcuts_active,nested_passthrough,
            uu_core::hotkeys::Modifiers{ctrl:default_chord,alt:default_chord,..Default::default()},false,already_down)
    }
    fn event_with_bindings(&mut self,key:Key,pressed:bool,remote_active:bool,shortcuts_active:bool,nested_passthrough:bool,
        modifiers:uu_core::hotkeys::Modifiers,right_alt:bool,already_down:bool)->Decision {
        if !pressed {
            return self.release(key);
        }
        let vk = key.vk;
        let altgr = self.down(0xa5);
        let Some(slot) = key.slot() else {
            return Decision::Forward;
        };
        let held = &mut self.held[slot];
        if let Some(owner) = *held {
            return match owner {
                Held::Remote(key) if remote_active => Decision::Remote { key, pressed: true },
                _ => Decision::Consume,
            };
        }
        // Do not steal the release of a key already pressed before capture.
        // Win is the system-shell chord owner: during active capture, a new
        // physical Win down must not be reclassified as preheld just because
        // GetAsyncKeyState has already updated. Otherwise Win+V becomes a
        // mixed chord (remote V, local Start menu).
        if already_down && !matches!(vk,0x5b|0x5c) {
            return Decision::Forward;
        }
        if shortcuts_active {
            let action=self.bindings.find(vk,modifiers,nested_passthrough,true,altgr||right_alt);
            if let Some(action) = action {
                *held = Some(Held::Consumed);
                return Decision::Shortcut(action);
            }
        }
        if !remote_active { return Decision::Forward; }
        *held = Some(Held::Remote(key));
        Decision::Remote { key, pressed: true }
    }

    fn release(&mut self, key: Key) -> Decision {
        match key.slot().and_then(|slot| self.held[slot].take()) {
            Some(Held::Remote(key)) => Decision::Remote { key, pressed: false },
            Some(Held::Consumed) => Decision::Consume,
            _ => Decision::Forward,
        }
    }
}
/// A recipient change cannot split a held chord across remote sessions. Keep
/// consuming the captured keys, and wait for old modifiers to unwind before
/// granting a new recipient input. This applies to every key and every window.
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
pub struct RecipientKeys {
    pub keys: Keys,
    recipient: (isize,u64),
    blocked_chord: bool,
    consume_chord: bool,
    bindings_blocked: bool,
}
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
impl RecipientKeys {
    pub const fn new() -> Self {Self {keys:Keys::new(),recipient:(0,0),blocked_chord:false,consume_chord:false,bindings_blocked:false}}
    pub fn select(&mut self, recipient:(isize,u64), modifiers:&Modifiers) {
        if self.recipient != recipient {
            self.consume_chord = modifiers.any() && (self.consume_chord || self.keys.remote_modifier());
            self.keys.suspend();
            self.blocked_chord = modifiers.any();
            self.recipient = recipient;
        }
    }
    pub fn configure(&mut self,bindings:&uu_core::hotkeys::Bindings,modifiers:&Modifiers) {
        if self.keys.bindings!=*bindings {
            let held=modifiers.any()||self.keys.remote_modifier();
            self.keys.suspend();self.keys.bindings=bindings.clone();
            self.blocked_chord=held;self.consume_chord=held;
            self.bindings_blocked=held;
        }
    }
    pub fn ready(&mut self,modifiers:&Modifiers)->bool {
        if !modifiers.any() { self.blocked_chord=false;self.consume_chord=false;self.bindings_blocked=false; }
        !self.blocked_chord
    }

    /// The old remote keyboard state has been released. Keep ownership of
    /// old repeats/ups, but don't let unobserved old modifiers gate fresh keys.
    /// OS-visible modifiers are still local pre-held input at this boundary.
    #[cfg(any(windows, test))]
    pub fn restart_source(&mut self, system: &Modifiers) {
        self.keys.suspend();
        self.blocked_chord = system.any();
        self.consume_chord = false;
        self.bindings_blocked = false;
    }

    #[cfg(any(windows, test))]
    pub fn observed_release(&mut self, vk: u32) -> Decision {
        self.keys.release(Key::virtual_key(vk))
    }

    #[cfg(test)]
    pub fn event(&mut self,vk:u32,pressed:bool,route:WindowRoute,modifiers:&Modifiers,already_down:bool)->Decision {
        self.event_key(Key::virtual_key(vk), pressed, route, modifiers, already_down)
    }

    pub fn event_key(&mut self,key:Key,pressed:bool,route:WindowRoute,modifiers:&Modifiers,already_down:bool)->Decision {
        let ready=self.ready(modifiers);
        // Recipient changes suspend remote input until the old modifiers
        // unwind. Local commands retain their window ownership and can still
        // match fresh keys, so a held modifier can navigate several sessions.
        // Rebinding still requires releasing the old chord before matching.
        let decision=self.keys.event_with_bindings(key,pressed,route.input&&route.foreground&&ready,
            route.shortcuts&&route.foreground&&!self.bindings_blocked,
            route.nested_passthrough,modifiers.shortcut_modifiers(),modifiers.altgr(),already_down);
        // Once capture has released, the local desktop owns fresh presses.
        // Repeats and releases of retired presses were handled above.
        if route.input && route.foreground && !ready && self.consume_chord && decision==Decision::Forward {
            self.keys.consume(key,pressed)
        } else {
            decision
        }
    }
}
/// WM_KEY* uses generic modifiers; scan code and extended bit retain sides.
#[cfg_attr(not(any(windows,test)),allow(dead_code))]
pub fn sided_vk(vk:u32,lparam:usize)->u32 {
    match vk {
        0x10=>if (lparam>>16)&0xff==0x36 {0xa1}else{0xa0},
        0x11=>if lparam&(1<<24)!=0 {0xa3}else{0xa2},
        0x12=>if lparam&(1<<24)!=0 {0xa5}else{0xa4},
        _=>vk,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_fallback_proves_one_gap_until_a_new_hook_callback() {
        let source = HookContinuity::new();
        assert!(!source.observe_missing_hook(10), "no active hook evidence");
        source.observe_hook(12);
        for at in [10, 11, 12] { assert!(!source.observe_missing_hook(at)); }
        assert!(source.observe_missing_hook(13));
        assert!(!source.observe_missing_hook(30));
        assert_eq!(source.gap(), 13);
        source.observe_hook(13);
        assert!(!source.observe_missing_hook(31), "a tie cannot reopen an epoch");
        source.observe_hook(14);
        assert!(source.observe_missing_hook(33));
        assert_eq!(source.gap(), 33);
    }

    #[test]
    fn retiring_a_lost_source_unblocks_fresh_keys_without_replaying_old_holds() {
        let route = WindowRoute { input: true, foreground: true, system_capture: true,
            shortcuts: true, nested_passthrough: false };
        for modifier in MODIFIER_KEYS {
            let mut mods = Modifiers::new();
            let mut keys = RecipientKeys::new();
            keys.select((1, 7), &mods);
            mods.observe(modifier, true);
            assert_eq!(keys.event(modifier, true, route, &mods, false), Decision::virtual_remote(modifier, true));
            keys.select((1, 8), &mods);
            assert_eq!(keys.event(0x41, true, route, &mods, false), Decision::Consume);
            assert_eq!(keys.event(0x41, false, route, &mods, false), Decision::Consume);

            // Missing up with no evidence is not a timeout. A confirmed
            // source outage, however, releases that scope, including keys
            // captured rather than visible to the OS's local state snapshot.
            let os = Modifiers::new();
            keys.restart_source(&os);
            assert_eq!(keys.event(0x41, true, route, &os, false), Decision::virtual_remote(0x41, true));
            assert_eq!(keys.event(0x41, false, route, &os, false), Decision::virtual_remote(0x41, false));
            assert_eq!(keys.observed_release(modifier), Decision::Consume, "late up stays with the retired capture");
            mods.observe(modifier, false);
            assert_eq!(keys.event(modifier, true, route, &mods, false), Decision::virtual_remote(modifier, true));
        }
    }

    #[test]
    fn retiring_a_lost_source_preserves_a_system_owned_held_chord() {
        let mut keys = RecipientKeys::new();
        let mut mods = Modifiers::from_key_state(|vk| vk == MODIFIER_KEYS[0]);
        keys.select((1, 7), &mods);
        keys.restart_source(&mods);
        let route = WindowRoute { input: true, foreground: true, system_capture: true,
            shortcuts: true, nested_passthrough: false };
        assert_eq!(keys.event(0x41, true, route, &mods, false), Decision::Forward);
        mods.observe(MODIFIER_KEYS[0], false);
        assert_eq!(keys.event(MODIFIER_KEYS[0], false, route, &mods, false), Decision::Forward);
        assert_eq!(keys.event(0x41, true, route, &mods, false), Decision::virtual_remote(0x41, true));
    }

    #[test]
    fn extended_arrows_and_keypad_keep_independent_owners_with_the_same_vk() {
        use crate::input_capture::{KeyChange, RemoteKeys};
        use crate::native_keys::hid_for_key;

        let route = WindowRoute {
            input: true, foreground: true, system_capture: true, shortcuts: false,
            nested_passthrough: false,
        };
        let modifiers = Modifiers::new();
        let mut keys = RecipientKeys::new();
        let mut sent = RemoteKeys::default();
        for (vk, scan, arrow_usage, keypad_usage) in [
            (0x26, 0x48, 0x52, 0x60),
            (0x28, 0x50, 0x51, 0x5a),
            (0x25, 0x4b, 0x50, 0x5c),
            (0x27, 0x4d, 0x4f, 0x5e),
        ] {
            let arrow = Key::from_window(vk, (scan << 16) | (1 << 24));
            let keypad = Key::from_window(vk, scan << 16);
            assert_ne!(arrow.slot(), keypad.slot());
            assert_eq!(hid_for_key(arrow), Some(arrow_usage));
            assert_eq!(hid_for_key(keypad), Some(keypad_usage));
            for (key, pressed) in [(arrow, true), (keypad, true), (arrow, false), (keypad, false)] {
                assert_eq!(
                    keys.event_key(key, pressed, route, &modifiers, false),
                    Decision::Remote { key, pressed },
                );
                let expected = if pressed { KeyChange::Press } else { KeyChange::Release };
                assert_eq!(sent.event_key(key, pressed), expected);
            }
            assert!(sent.is_empty());
        }
    }
    #[test]
    fn navigation_and_remote_arrows_keep_their_original_release_owner() {
        let mut modifiers=Modifiers::new();modifiers.observe(0xa2,true);modifiers.observe(0xa4,true);
        let windowed=WindowRoute{input:true,foreground:true,system_capture:false,shortcuts:true,nested_passthrough:false};
        let captured=WindowRoute{system_capture:true,..windowed};
        let mut keys=Keys::new();
        assert_eq!(keys.window_event(0x27,true,windowed,&Modifiers::new(),false),Decision::virtual_remote(0x27, true));
        assert_eq!(keys.window_event(0x27,true,captured,&modifiers,true),Decision::virtual_remote(0x27, true));
        assert_eq!(keys.window_event(0x27,false,captured,&modifiers,false),Decision::virtual_remote(0x27, false));
        assert_eq!(keys.window_event(0x27,true,windowed,&modifiers,false),Decision::Shortcut(Action::NextDisplay));
        assert_eq!(keys.window_event(0x27,true,captured,&modifiers,true),Decision::Consume);
        assert_eq!(keys.window_event(0x27,false,WindowRoute{foreground:false,..windowed},&Modifiers::new(),false),Decision::Consume);
        assert_eq!(keys.window_event(0x27,true,WindowRoute{foreground:false,..windowed},&modifiers,false),Decision::Forward);
        assert_eq!(keys.window_event(0x27,true,WindowRoute{nested_passthrough:true,..windowed},&modifiers,false),Decision::virtual_remote(0x27, true));
    }
    #[test]
    fn default_commands_use_ctrl_alt_and_preserve_release_ownership() {
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        let mut keys=Keys::new();let mut mods=Modifiers::new();
        for vk in [0xa2,0xa4] {mods.observe(vk,true);}
        mods.observe(0xa0,true);
        assert_eq!(keys.window_event(0x53,true,route,&mods,false),Decision::virtual_remote(0x53, true));
        assert_eq!(keys.window_event(0x53,false,route,&mods,true),Decision::virtual_remote(0x53, false));
        mods.observe(0xa0,false);
        assert_eq!(keys.window_event(0x53,true,route,&mods,false),Decision::Shortcut(Action::Stats));
        for vk in [0xa2,0xa4,0xa0] {mods.observe(vk,false);}
        assert_eq!(keys.window_event(0x53,true,route,&mods,true),Decision::Consume);
        assert_eq!(keys.window_event(0x53,false,WindowRoute{foreground:false,..route},&mods,true),Decision::Consume);
        mods.observe(0xa2,true);mods.observe(0xa4,true);mods.observe(0xa5,true);
        assert_eq!(keys.window_event(0x53,true,route,&mods,false),Decision::virtual_remote(0x53, true),"AltGr remains remote");
    }
    #[test]
    fn configured_native_bindings_preserve_transition_ownership_and_altgr_text() {
        let mut keys=RecipientKeys::new();let mut mods=Modifiers::new();
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        let mut bindings=uu_core::hotkeys::Bindings::default();
        bindings.set(Action::Stats,vec![uu_core::hotkeys::Chord::ctrl_alt(0x41)]);
        keys.configure(&bindings,&mods);
        mods.observe(0xa2,true);mods.observe(0xa4,true);
        assert_eq!(keys.event(0x41,true,route,&mods,false),Decision::Shortcut(Action::Stats));
        assert_eq!(keys.event(0x41,true,route,&mods,true),Decision::Consume);
        assert_eq!(keys.event(0x41,false,route,&Modifiers::new(),true),Decision::Consume);
        mods.observe(0xa5,true);
        assert_eq!(keys.event(0x41,true,route,&mods,false),Decision::virtual_remote(0x41, true));
        keys.event(0x41,false,route,&mods,true);
        mods.observe(0xa5,false);
        bindings.set(Action::Stats,vec![uu_core::hotkeys::Chord::ctrl_alt(0x42)]);
        keys.configure(&bindings,&mods);
        assert_eq!(keys.event(0x42,true,route,&mods,false),Decision::Consume);
        assert_eq!(keys.event(0x42,false,route,&Modifiers::new(),true),Decision::Consume);
        mods=Modifiers::new();keys.event(0x20,false,route,&mods,true);
        mods.observe(0xa2,true);mods.observe(0xa4,true);
        assert_eq!(keys.event(0x42,true,route,&mods,false),Decision::Shortcut(Action::Stats));
    }
    #[test]
    fn recipient_change_consumes_old_chord_until_every_modifier_is_released() {
        let mut keys=RecipientKeys::new();
        let mut modifiers=Modifiers::new();
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        keys.select((1,1),&modifiers);
        for modifier in [0x5b,0xa2,0xa0] {
            modifiers.observe(modifier,true);
            assert_eq!(keys.event(modifier,true,route,&modifiers,false),Decision::virtual_remote(modifier, true));
        }
        assert_eq!(keys.event(0x56,true,route,&modifiers,false),Decision::virtual_remote(0x56, true));
        // Switch tabs, then native windows, without any physical release.
        keys.select((1,2),&modifiers);
        keys.select((2,3),&modifiers);
        assert_eq!(keys.event(0x56,true,route,&modifiers,true),Decision::Consume);
        assert_eq!(keys.event(0x56,false,route,&modifiers,false),Decision::Consume);
        for modifier in [0x5b,0xa2] {
            modifiers.observe(modifier,false);
            assert_eq!(keys.event(modifier,false,route,&modifiers,false),Decision::Consume);
            assert_eq!(keys.event(0x41,true,route,&modifiers,false),Decision::Consume);
            assert_eq!(keys.event(0x41,false,route,&modifiers,false),Decision::Consume);
        }
        modifiers.observe(0xa0,false);
        assert_eq!(keys.event(0xa0,false,route,&modifiers,false),Decision::Consume);
        assert_eq!(keys.event(0x41,true,route,&modifiers,false),Decision::virtual_remote(0x41, true));
        assert_eq!(keys.event(0x41,false,route,&modifiers,false),Decision::virtual_remote(0x41, false));
    }
    #[test]
    fn old_capture_does_not_consume_fresh_local_keys() {
        let active = WindowRoute {
            input: true, foreground: true, system_capture: true,
            shortcuts: true, nested_passthrough: false,
        };
        let mut keys = RecipientKeys::new();
        let mut modifiers = Modifiers::new();
        keys.select((1, 1), &modifiers);
        modifiers.observe(0x5b, true);
        assert_eq!(keys.event(0x5b, true, active, &modifiers, false),
            Decision::virtual_remote(0x5b, true));
        assert_eq!(keys.event(0x56, true, active, &modifiers, false),
            Decision::virtual_remote(0x56, true));

        keys.select((0, 0), &modifiers);
        for local in [WindowRoute { input: false, ..active }, WindowRoute { foreground: false, ..active }] {
            assert_eq!(keys.event(0x41, true, local, &modifiers, false), Decision::Forward);
            assert_eq!(keys.event(0x41, false, local, &modifiers, true), Decision::Forward);
            assert_eq!(keys.event(0x56, true, local, &modifiers, true), Decision::Consume);
        }
        assert_eq!(keys.event(0x56, false, active, &modifiers, true), Decision::Consume);
        modifiers.observe(0x5b, false);
        assert_eq!(keys.event(0x5b, false, active, &modifiers, true), Decision::Consume);
    }

    #[test]
    fn verified_window_release_restores_shortcut_matching_and_releases_remote_once() {
        let route = WindowRoute {
            input: true, foreground: true, system_capture: true,
            shortcuts: true, nested_passthrough: false,
        };
        for win in [0x5b, 0x5c] {
            let mut modifiers = HookModifiers::new();
            modifiers.seed(Modifiers::new(), 10);
            let mut keys = RecipientKeys::new();
            keys.select((1, 1), &modifiers.state);
            modifiers.observe(win, true, 20);
            assert_eq!(keys.event(win, true, route, &modifiers.state, false),
                Decision::virtual_remote(win, true));
            let mut forwarded = Vec::new();
            for at in [30, 31] {
                modifiers.recover_releases(at, |index| {
                    (if MODIFIER_KEYS[index] == win { 25 } else { 0 }, false)
                }, |vk| forwarded.push(keys.observed_release(vk)));
            }
            assert_eq!(forwarded, [Decision::virtual_remote(win, false)]);
            assert!(!modifiers.state.win());
            for vk in [0xa2, 0xa4] {
                modifiers.observe(vk, true, 32);
                assert_eq!(keys.event(vk, true, route, &modifiers.state, false),
                    Decision::virtual_remote(vk, true));
            }
            assert_eq!(keys.event(0x46, true, route, &modifiers.state, false),
                Decision::Shortcut(Action::Fullscreen));
        }
    }

    #[test]
    fn recovery_keeps_true_holds_and_ignores_older_or_unordered_releases() {
        let mut modifiers = HookModifiers::new();
        modifiers.seed(Modifiers::from_key_state(|vk| vk == 0xa5), 10);
        modifiers.observe(0x5b, true, 20);
        modifiers.observe(0x5b, true, 19);
        modifiers.observe(0x5c, true, 25);
        for left_transition in [(0, false), (19, false), (20, false), (41, false), (39, true)] {
            modifiers.recover_releases(40, |index| match MODIFIER_KEYS[index] {
                0x5b => left_transition,
                0x5c => (24, false),
                0xa5 => (9, false),
                _ => (0, false),
            }, |_| panic!("no release newer than that side's down and no later than the current event"));
        }
        modifiers.recover_releases(42, |index| {
            (if MODIFIER_KEYS[index] == 0x5b { 41 } else { 0 }, false)
        }, |vk| assert_eq!(vk, 0x5b));
        assert!(modifiers.state.win(), "right Win stays held");
        assert!(modifiers.state.altgr(), "right Alt stays held");
        modifiers.observe(0x5c, false, 43);
        assert!(!modifiers.state.win());
    }

    #[test]
    fn boss_key_can_be_triggered_repeatedly_while_holding_modifiers() {
        let mut keys=RecipientKeys::new();let mut modifiers=Modifiers::new();
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        keys.select((10,1),&modifiers);
        for modifier in [0xa2,0xa4] { // Ctrl, Alt
            modifiers.observe(modifier,true);
            assert_eq!(keys.event(modifier,true,route,&modifiers,false),Decision::virtual_remote(modifier, true));
        }
        // First B press -> triggers BossKey
        assert_eq!(keys.event(0x42,true,route,&modifiers,false),Decision::Shortcut(Action::BossKey));
        // While holding B down, auto-repeat -> consumed
        assert_eq!(keys.event(0x42,true,route,&modifiers,true),Decision::Consume);
        // Release B -> consumed
        assert_eq!(keys.event(0x42,false,route,&modifiers,false),Decision::Consume);
        // Press B again while Ctrl+Alt is still held down -> triggers BossKey again!
        assert_eq!(keys.event(0x42,true,route,&modifiers,false),Decision::Shortcut(Action::BossKey));
    }
    #[test]
    fn local_commands_can_navigate_repeatedly_while_old_remote_modifiers_stay_suspended() {
        let mut keys=RecipientKeys::new();let mut modifiers=Modifiers::new();
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        keys.select((10,1),&modifiers);
        for modifier in [0xa2,0xa4] {
            modifiers.observe(modifier,true);
            assert_eq!(keys.event(modifier,true,route,&modifiers,false),Decision::virtual_remote(modifier, true));
        }
        for (session,key,action) in [(2,0x27,Action::NextDisplay),(1,0x25,Action::PreviousDisplay),(2,0x27,Action::NextDisplay)] {
            assert_eq!(keys.event(key,true,route,&modifiers,false),Decision::Shortcut(action));
            keys.select((10,session),&modifiers);
            assert_eq!(keys.event(key,true,route,&modifiers,true),Decision::Consume);
            assert_eq!(keys.event(key,false,route,&modifiers,false),Decision::Consume);
            assert_eq!(keys.event(0x41,true,route,&modifiers,false),Decision::Consume);
            assert_eq!(keys.event(0x41,false,route,&modifiers,false),Decision::Consume);
        }
        assert_eq!(keys.event(0x25,true,WindowRoute{nested_passthrough:true,..route},&modifiers,false),Decision::Consume);
        assert_eq!(keys.event(0x25,false,route,&modifiers,false),Decision::Consume);
        let mut bindings=uu_core::hotkeys::Bindings::default();
        bindings.set(Action::NextDisplay,vec![uu_core::hotkeys::Chord::ctrl_alt(0x70)]);
        keys.configure(&bindings,&modifiers);
        assert_eq!(keys.event(0x70,true,route,&modifiers,false),Decision::Consume,"binding changes still wait for modifier release");
        assert_eq!(keys.event(0x70,false,route,&modifiers,false),Decision::Consume);
        for modifier in [0xa2,0xa4] {
            modifiers.observe(modifier,false);
            assert_eq!(keys.event(modifier,false,route,&modifiers,false),Decision::Consume);
        }
        assert_eq!(keys.event(0x41,true,route,&modifiers,false),Decision::virtual_remote(0x41, true));
    }
    #[test]
    fn a_local_preheld_chord_stays_local_when_a_recipient_is_selected() {
        let mut keys=RecipientKeys::new();
        let mut modifiers=Modifiers::new();
        modifiers.observe(0x5b,true);
        keys.select((1,1),&modifiers);
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        assert_eq!(keys.event(0x56,true,route,&modifiers,false),Decision::Forward);
        assert_eq!(keys.event(0x56,false,route,&modifiers,false),Decision::Forward);
        modifiers.observe(0x5b,false);
        assert_eq!(keys.event(0x5b,false,route,&modifiers,false),Decision::Forward);
        assert_eq!(keys.event(0x41,true,route,&modifiers,false),Decision::virtual_remote(0x41, true));
    }
    #[test]
    fn local_fullscreen_chord_keeps_ownership_across_capture_changes() {
        let mut modifiers=Modifiers::new();
        let mut hook=Keys::new();
        let mut window=Keys::new();
        for vk in [0xa2,0xa4] {
            modifiers.observe(vk,true);
            assert_eq!(hook.event_with_shortcuts(vk,true,true,true,false,modifiers.shortcut_chord(),false),Decision::virtual_remote(vk, true));
        }
        assert_eq!(hook.event_with_shortcuts(0x46,true,true,true,false,modifiers.shortcut_chord(),false),Decision::Shortcut(Action::Fullscreen));
        // The hook swallowed Ctrl/Alt: Windows async state and the other
        // route's ownership table both say "up" after leaving fullscreen.
        assert!(!window.down(0xa2));assert!(!window.down(0xa4));
        assert_eq!(hook.event_with_shortcuts(0x46,true,false,true,false,modifiers.shortcut_chord(),false),Decision::Consume);
        assert_eq!(hook.event_with_shortcuts(0x46,false,false,true,false,modifiers.shortcut_chord(),false),Decision::Consume);
        // A second tap while the same modifiers remain held is still local.
        assert_eq!(hook.event_with_shortcuts(0x46,true,false,true,false,modifiers.shortcut_chord(),false),Decision::Shortcut(Action::Fullscreen));
        assert_eq!(hook.event_with_shortcuts(0x46,false,true,true,false,modifiers.shortcut_chord(),false),Decision::Consume);
        // An unreserved letter still traverses the ordinary window route.
        assert_eq!(hook.event_with_shortcuts(0x41,true,false,true,false,modifiers.shortcut_chord(),false),Decision::Forward);
        assert_eq!(window.event_with_shortcuts(0x41,true,true,true,false,modifiers.shortcut_chord(),false),Decision::virtual_remote(0x41, true));
        for vk in [0xa4,0xa2] {
            modifiers.observe(vk,false);
            assert_eq!(hook.event_with_shortcuts(vk,false,false,true,false,modifiers.shortcut_chord(),false),Decision::virtual_remote(vk, false));
        }
        assert!(!modifiers.shortcut_chord());
    }
    #[test]
    fn client_commands_are_local_without_remote_control_or_system_capture() {
        for (vk,action) in [(0x46,Action::Fullscreen),(0x58,Action::Fullscreen),(0x51,Action::Exit),
            (0x53,Action::Stats),(0x4d,Action::Mute),(0x48,Action::Menu),(0x52,Action::RemoteHdr),(0x5a,Action::Capture),(0x50,Action::MouseMode),(0x43,Action::CursorMode),(0x56,Action::Vsync)] {
            let mut keys=Keys::new();
            assert_eq!(keys.event_with_shortcuts(vk,true,false,true,false,true,false),Decision::Shortcut(action));
            assert_eq!(keys.event_with_shortcuts(vk,true,false,false,false,false,false),Decision::Consume);
            assert_eq!(keys.event_with_shortcuts(vk,false,false,false,false,false,false),Decision::Consume);
            assert_eq!(keys.event_with_shortcuts(vk,true,false,false,false,true,false),Decision::Forward);
        }
        let mut keys=Keys::new();
        assert_eq!(keys.event_with_shortcuts(0x46,true,false,true,false,true,true),Decision::Forward);
        assert_eq!(keys.event_with_shortcuts(0x46,false,false,true,false,true,false),Decision::Forward);
    }
    #[test]
    fn active_capture_owns_win_chord_even_when_async_state_reports_preheld() {
        let mut keys = Keys::new();
        assert_eq!(
            keys.event_with_shortcuts(0x5b, true, true, false, false, false, true),
            Decision::virtual_remote(0x5b, true)
        );
        assert_eq!(
            keys.event_with_shortcuts(0x56, true, true, false, false, false, false),
            Decision::virtual_remote(0x56, true)
        );
        assert_eq!(
            keys.event_with_shortcuts(0x56, false, true, false, false, false, false),
            Decision::virtual_remote(0x56, false)
        );
        assert_eq!(
            keys.event_with_shortcuts(0x5b, false, true, false, false, false, false),
            Decision::virtual_remote(0x5b, false)
        );
    }

    #[test]
    fn nested_passthrough_forwards_ctrl_alt_but_keeps_f12_local() {
        let mut keys = Keys::new();
        assert_eq!(
            keys.event_with_shortcuts(0x53, true, true, true, true, true, false),
            Decision::virtual_remote(0x53, true)
        );
        assert_eq!(
            keys.event_with_shortcuts(0x53, false, true, true, true, true, false),
            Decision::virtual_remote(0x53, false)
        );
        assert_eq!(
            Keys::new().event_with_shortcuts(0x7b, true, true, true, true, true, false),
            Decision::Shortcut(Action::ToggleNested)
        );
    }

    #[test]
    fn modifiers_observed_before_capture_preserve_altgr_and_release_order() {
        let mut modifiers=Modifiers::new();
        modifiers.observe(0xa2,true);modifiers.observe(0xa5,true);
        assert!(!modifiers.shortcut_chord());
        let mut keys=Keys::new();
        assert_eq!(keys.event_with_shortcuts(0x46,true,true,true,false,modifiers.shortcut_chord(),false),Decision::virtual_remote(0x46, true));
        modifiers.observe(0xa4,true); // Right Alt remains held: still AltGr.
        assert!(!modifiers.shortcut_chord());
        modifiers.observe(0xa5,false);
        assert!(modifiers.shortcut_chord());
        modifiers.observe(0xa3,true);modifiers.observe(0xa2,false);
        assert!(modifiers.shortcut_chord());
        modifiers.observe(0xa3,false);
        assert!(!modifiers.shortcut_chord());
        modifiers.observe(0xa0,true);modifiers.observe(0x5c,true);
        assert!(modifiers.win()&&modifiers.shift());
        modifiers.observe(0xa0,false);modifiers.observe(0x5c,false);
        assert!(!modifiers.win()&&!modifiers.shift());
    }
    #[test]
    fn altgr_text_never_exits_or_toggles_the_local_stream() {
        for vk in [0x51,0x53,0x4d,0x48,0x46,0x58,0x5a,0x50,0x43] {
            let mut keys=Keys::new();
            assert_eq!(keys.event(0xa2,true,true,false,false),Decision::virtual_remote(0xa2, true));
            assert_eq!(keys.event(0xa5,true,true,false,false),Decision::virtual_remote(0xa5, true));
            assert_eq!(keys.event(vk,true,true,true,false),Decision::virtual_remote(vk, true));
            assert_eq!(keys.event(vk,false,true,true,false),Decision::virtual_remote(vk, false));
        }
        // Also protect capture enabled while Right Alt was already held.
        assert!(!shortcut_chord(true,true,true));
        assert!(shortcut_chord(true,true,false));
        let mut keys=Keys::new();
        assert_eq!(keys.event(0x51,true,true,shortcut_chord(true,true,true),false),Decision::virtual_remote(0x51, true));
        assert_eq!(keys.event(0x51,false,true,false,false),Decision::virtual_remote(0x51, false));
        assert_eq!(keys.event(0x51,true,true,shortcut_chord(true,true,false),false),Decision::Shortcut(Action::Exit));
    }
    #[test]
    fn captured_mute_and_hdr_chords_own_repeats_and_release_after_focus_loss() {
        for (vk, action) in [(0x4d, Action::Mute), (0x48, Action::Menu), (0x52, Action::RemoteHdr)] {
            let mut keys = Keys::new();
            assert_eq!(keys.event(vk, true, true, true, false), Decision::Shortcut(action));
            assert_eq!(keys.event(vk, true, true, false, false), Decision::Consume);
            assert_eq!(keys.event(vk, false, false, false, false), Decision::Consume);
            assert_eq!(keys.event(vk, true, true, false, false), Decision::virtual_remote(vk, true));
        }
    }
    #[test]
    fn native_keys_preserve_oem_punctuation_numpad_functions_and_modifier_sides() {
        for vk in [0xba,0xbb,0xbc,0xbd,0xbe,0xbf,0xc0,0xdb,0xdc,0xdd,0xde,0xe2,0x60,0x6f,0x70,0x87] {
            assert_eq!(sided_vk(vk,0),vk);
            let mut keys=Keys::new();assert_eq!(keys.event(vk,true,true,false,false),Decision::virtual_remote(vk, true));
            assert_eq!(keys.event(vk,false,true,false,false),Decision::virtual_remote(vk, false));
        }
        assert_eq!(sided_vk(0x10,0x36<<16),0xa1);assert_eq!(sided_vk(0x10,0x2a<<16),0xa0);
        assert_eq!(sided_vk(0x11,1<<24),0xa3);assert_eq!(sided_vk(0x12,1<<24),0xa5);
    }
    #[test]
    fn capture_owns_every_virtual_key_without_system_chord_exceptions() {
        // The hook must swallow each down/repeat/up, including injected input.
        // Win+Shift+arrows, Win alone and Alt+Tab all use the same path.
        for vk in 1..=255 {
            let mut keys=Keys::new();
            assert_eq!(keys.event(vk,true,true,false,false),Decision::virtual_remote(vk, true));
            assert_eq!(keys.event(vk,true,true,false,true),Decision::virtual_remote(vk, true));
            assert_eq!(keys.event(vk,false,true,false,true),Decision::virtual_remote(vk, false));
        }
    }
    #[test]
    fn win_chords_are_exclusively_hook_owned_or_entirely_local() {
        for win in [0x5b,0x5c] {
            for chord in [vec![win],vec![win,0xa0,0x25],vec![win,0xa1,0x27],vec![win,0x44],vec![win,0xa2,0x25]] {
                for capture in [false,true] {
                    let mut modifiers=Modifiers::new();
                    let mut hook=Keys::new();let mut window=Keys::new();
                    for (vk,pressed) in chord.iter().copied().map(|vk|(vk,true))
                        .chain(chord.iter().rev().copied().map(|vk|(vk,false))) {
                        modifiers.observe(vk,pressed);
                        let event=hook.event(vk,pressed,capture,false,false);
                        if capture {assert_eq!(event,Decision::virtual_remote(vk, pressed));}
                        else {
                            assert_eq!(event,Decision::Forward);
                            let remote=!local_system_key(vk,modifiers.win());
                            assert_eq!(window.event_with_shortcuts(vk,pressed,remote,false,false,false,false),Decision::Forward);
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn window_input_is_immediate_with_capture_even_before_any_hook_callback() {
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        for chord in [vec![0x5b],vec![0x5c,0xa0,0x27],vec![0xa4,0x09],vec![0x41]] {
            let mut modifiers=Modifiers::new();
            let mut window=Keys::new();
            let mut remote=crate::input_capture::RemoteKeys::default();
            for (vk,pressed) in chord.iter().copied().map(|vk|(vk,true))
                .chain(chord.iter().rev().copied().map(|vk|(vk,false))) {
                modifiers.observe(vk,pressed);
                let event=window.window_event(vk,pressed,route,&modifiers,false);
                assert_eq!(event,Decision::virtual_remote(vk, pressed));
                assert_eq!(remote.event(vk,pressed),if pressed {crate::input_capture::KeyChange::Press}else{crate::input_capture::KeyChange::Release});
            }
        }
    }
    #[test]
    fn window_releases_keep_ownership_after_capture_focus_or_input_changes() {
        let active=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        for route in [WindowRoute{system_capture:false,..active},WindowRoute{foreground:false,..active},WindowRoute{input:false,..active}] {
            let mut modifiers=Modifiers::new();let mut keys=Keys::new();
            for vk in [0x5b,0xa0,0x25] {
                modifiers.observe(vk,true);
                assert_eq!(keys.window_event(vk,true,active,&modifiers,false),Decision::virtual_remote(vk, true));
            }
            for vk in [0x25,0xa0,0x5b] {
                modifiers.observe(vk,false);
                assert_eq!(keys.window_event(vk,false,route,&modifiers,true),Decision::virtual_remote(vk, false));
                assert_eq!(keys.window_event(vk,false,route,&modifiers,true),Decision::Forward);
            }
        }
        let released=WindowRoute{system_capture:false,..active};
        let mut modifiers=Modifiers::new();let mut keys=Keys::new();
        for (vk,pressed) in [(0x5b,true),(0x41,true),(0x41,false),(0x5b,false)] {
            modifiers.observe(vk,pressed);
            assert_eq!(keys.window_event(vk,pressed,released,&modifiers,false),Decision::Forward);
        }
    }
    #[test]
    fn window_client_commands_work_before_control_is_ready_and_keep_their_release() {
        let pending=WindowRoute{input:false,foreground:true,system_capture:false,shortcuts:true,nested_passthrough:false};
        let mut modifiers=Modifiers::new();modifiers.observe(0xa2,true);modifiers.observe(0xa4,true);
        let mut window=Keys::new();
        assert_eq!(window.window_event(0x46,true,pending,&modifiers,false),Decision::Shortcut(Action::Fullscreen));
        let unfocused=WindowRoute{foreground:false,..pending};
        assert_eq!(window.window_event(0x46,true,unfocused,&modifiers,true),Decision::Consume);
        assert_eq!(window.window_event(0x46,false,unfocused,&modifiers,true),Decision::Consume);
    }
    #[test]
    fn duplicate_window_and_hook_modifier_events_do_not_send_extra_transitions() {
        let route=WindowRoute{input:true,foreground:true,system_capture:true,shortcuts:true,nested_passthrough:false};
        let mut window=Keys::new();let mut hook=Keys::new();let mut modifiers=Modifiers::new();
        let mut remote=crate::input_capture::RemoteKeys::default();
        for (vk,pressed) in [(0x5b,true),(0xa4,true),(0xa4,false),(0x5b,false)] {
            modifiers.observe(vk,pressed);
            let mut changes=Vec::new();
            for event in [hook.event(vk,pressed,true,false,false),window.window_event(vk,pressed,route,&modifiers,false)] {
                if let Decision::Remote{key,pressed}=event {changes.push(remote.event_key(key,pressed));}
            }
            assert_eq!(changes,vec![if pressed {crate::input_capture::KeyChange::Press}else{crate::input_capture::KeyChange::Release},crate::input_capture::KeyChange::None]);
        }
    }
    #[test]
    fn window_message_modifier_snapshot_does_not_follow_later_hook_events() {
        let message=Modifiers::from_key_state(|_|false);
        let later_hook=Modifiers::from_key_state(|vk|[0x5b,0xa2,0xa4].contains(&vk));
        assert!(!message.win());assert!(!message.shortcut_chord());
        assert!(later_hook.win());assert!(later_hook.shortcut_chord());
        let message=Modifiers::from_key_state(|vk|vk==0x5c);
        assert!(local_system_key(0x27,message.win()));
    }
    #[test]
    fn capture_changes_preserve_release_ownership_for_entire_system_chord() {
        let mut keys=Keys::new();
        for vk in [0x5b,0xa0,0x27] {
            assert_eq!(keys.event(vk,true,true,false,false),Decision::virtual_remote(vk, true));
        }
        for vk in [0x27,0xa0,0x5b] {
            assert_eq!(keys.event(vk,false,false,false,true),Decision::virtual_remote(vk, false));
        }
        let mut modifiers=Modifiers::new();
        for vk in [0x5c,0xa2,0xa4] {modifiers.observe(vk,true);}
        let snapshot=Modifiers::from_key_state(|vk|[0x5c,0xa2,0xa4].contains(&vk));
        assert!(snapshot.win());assert!(snapshot.shortcut_chord());
    }
    #[test]
    fn captured_system_key_owns_release_after_focus_loss_and_preserves_existing_keys() {
        let mut k = Keys::new();
        assert_eq!(
            k.event(0xa4, true, true, false, false),
            Decision::virtual_remote(0xa4, true)
        );
        assert_eq!(
            k.event(9, true, true, false, false),
            Decision::virtual_remote(9, true)
        );
        assert_eq!(
            k.event(9, false, false, false, false),
            Decision::virtual_remote(9, false)
        );
        assert_eq!(
            k.event(0xa4, false, false, false, false),
            Decision::virtual_remote(0xa4, false)
        );
        assert_eq!(k.event(0x11, true, true, false, true), Decision::Forward);
        assert_eq!(k.event(0x11, false, true, false, false), Decision::Forward);
    }
    #[test]
    fn local_escape_chord_never_sends_its_letter_or_repeat_remotely() {
        let mut k = Keys::new();
        assert_eq!(
            k.event(0x51, true, true, true, false),
            Decision::Shortcut(Action::Exit)
        );
        assert_eq!(k.event(0x51, true, true, true, false), Decision::Consume);
        assert_eq!(k.event(0x51, false, false, false, false), Decision::Consume);
        assert_eq!(k.event(0x51, true, false, true, false), Decision::Forward);
    }
}

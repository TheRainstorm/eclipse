//! User intent survives temporary UI/focus/control-channel interruptions.
use crate::keyboard_capture::{Key, KEY_SLOTS};
#[derive(Default)]
pub struct Capture {
    requested: bool,
    was_active: bool,
}
#[derive(Clone, Copy)]
pub struct Conditions {
    pub ready: bool,
    pub focused: bool,
    pub view_only: bool,
    pub local_ui: bool,
}
impl Capture {
    pub fn request(&mut self) {
        self.requested = true;
    }
    pub fn release(&mut self) {
        self.requested = false;
    }
    pub fn toggle(&mut self) {
        self.requested = !self.requested;
    }
    /// Activating the picture requests a grant even while ready is false.
    /// UI ownership and view-only policy still gate this explicit action.
    pub fn activate_picture(&mut self, conditions: Conditions, over_controls: bool) -> bool {
        if conditions.view_only || conditions.local_ui || over_controls { return false; }
        self.request();
        true
    }
    pub fn requested(&self) -> bool {
        self.requested
    }
    /// Intent is independent of the remote grant: a waiting viewer must keep
    /// requesting control, while focus/UI changes immediately relinquish it.
    pub fn wants_control(&self, conditions: Conditions) -> bool {
        self.requested && conditions.focused && !conditions.view_only && !conditions.local_ui
    }
    pub fn active(&self, conditions: Conditions) -> bool {
        conditions.ready && self.wants_control(conditions)
    }
    /// Release on a real stop, never when only the OS capture method changes.
    pub fn stopped(&mut self, conditions: Conditions) -> bool {
        let active = self.active(conditions);
        let stopped = self.was_active && !active;
        self.was_active = active;
        stopped
    }
    pub fn pointer(&self, conditions: Conditions, over_local_controls: bool) -> bool {
        self.active(conditions) && !over_local_controls
    }
    pub fn system(&self, conditions: Conditions, fullscreen: bool, enabled: bool) -> bool {
        self.active(conditions) && fullscreen && enabled
    }
}
/// Only this session's forwarded downs may produce remote releases.
/// Protocol adapters declare whether their peer requires held-key refresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyChange {
    None,
    Press,
    Repeat,
    Release,
}
const MODIFIER_REPEAT_INTERVAL: std::time::Duration=std::time::Duration::from_millis(30);
fn is_modifier(vk:u32)->bool {matches!(vk,0x10..=0x12|0x5b|0x5c|0xa0..=0xa5)}
pub struct RemoteKeys {
    down: [Option<Key>; KEY_SLOTS],
    last_modifier_repeat: Option<std::time::Instant>,
    forwarded_repeats: u64,
}
impl Default for RemoteKeys {
    fn default() -> Self {
        Self { down: [None; KEY_SLOTS], last_modifier_repeat: None, forwarded_repeats: 0 }
    }
}
impl RemoteKeys {
    #[cfg(test)]
    pub fn event(&mut self, vk: u32, pressed: bool) -> KeyChange {
        self.event_key(Key::virtual_key(vk), pressed)
    }

    pub fn event_key(&mut self, key: Key, pressed: bool) -> KeyChange {
        let Some(slot) = key.slot() else {
            return KeyChange::None;
        };
        let down = &mut self.down[slot];
        match (*down, pressed) {
            (None, true) => {
                *down = Some(key);
                if is_modifier(key.vk) {self.last_modifier_repeat=Some(std::time::Instant::now());}
                KeyChange::Press
            }
            (Some(held), true) if is_modifier(held.vk) => KeyChange::None,
            (Some(_), true) => {
                self.forwarded_repeats=self.forwarded_repeats.saturating_add(1);
                KeyChange::Repeat
            }
            (Some(_), false) => {
                *down = None;
                if !self.down[..256].iter().flatten().any(|key| is_modifier(key.vk)) {
                    self.last_modifier_repeat=None;
                }
                KeyChange::Release
            }
            (None, false) => KeyChange::None,
        }
    }
    /// One refresh timer for all held modifiers. Windows may stop their
    /// typematic events after a chord key. Protocol adapters explicitly declare
    /// whether their peer needs periodic refresh of held modifiers.
    pub fn modifier_repeats(&mut self, now: std::time::Instant, refresh_required: bool) -> Vec<Key> {
        // Native hosts retain successful downs until release/reset. Reinjecting
        // modifiers there starts a new shell chord after e.g. Win+V, so the
        // eventual Win up can open Start and dismiss the clipboard flyout.
        if !refresh_required { return Vec::new(); }
        let held: Vec<Key> = self.down[..256].iter().flatten().copied()
            .filter(|key| is_modifier(key.vk)).collect();
        if held.is_empty() {self.last_modifier_repeat=None;return held;}
        let Some(last)=self.last_modifier_repeat else {self.last_modifier_repeat=Some(now);return Vec::new();};
        if now.duration_since(last)<MODIFIER_REPEAT_INTERVAL {return Vec::new();}
        self.last_modifier_repeat=Some(now);
        self.forwarded_repeats=self.forwarded_repeats.saturating_add(held.len() as u64);
        held
    }
    pub fn forwarded_repeats(&self) -> u64 {self.forwarded_repeats}
    #[cfg(any(windows, test))]
    pub fn release_order(&self) -> Vec<Key> {
        let mut keys: Vec<_> = self.down.iter().flatten().copied().collect();
        // Finish ordinary chord keys before lifting their modifiers.
        keys.sort_by_key(|key| is_modifier(key.vk));
        keys
    }
    #[cfg(test)]
    pub fn held(&self) -> Vec<u32> {
        self.release_order().into_iter().map(|key| key.vk).collect()
    }
    pub fn is_empty(&self) -> bool {
        self.down.iter().all(Option::is_none)
    }
    pub fn clear(&mut self) {
        self.down.fill(None);
        self.last_modifier_repeat=None;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picture_activation_can_reacquire_a_released_grant_but_never_steals_local_ui() {
        let mut capture=Capture::default();
        let waiting=Conditions{ready:false,focused:true,view_only:false,local_ui:false};
        assert!(capture.activate_picture(waiting,false));
        assert!(capture.wants_control(waiting));
        assert!(!capture.active(waiting));
        assert!(capture.active(Conditions{ready:true,..waiting}));
        for (conditions,over) in [(Conditions{local_ui:true,..waiting},false),(Conditions{view_only:true,..waiting},false),(waiting,true)] {
            capture.release();
            assert!(!capture.activate_picture(conditions,over));
            assert!(!capture.requested());
        }
    }
    #[test]
    fn native_chords_keep_one_modifier_down_until_release_without_keepalives() {
        for modifier in [0x5b, 0x5c, 0xa0, 0xa2, 0xa4, 0xa5] {
            let mut remote = RemoteKeys::default();
            assert_eq!(remote.event(modifier,true),KeyChange::Press);
            assert_eq!(remote.event(0x56,true),KeyChange::Press);
            assert_eq!(remote.event(0x56,false),KeyChange::Release);
            let now=std::time::Instant::now();
            for tick in 1..=100 {
                assert!(remote.modifier_repeats(now+MODIFIER_REPEAT_INTERVAL*tick,false).is_empty());
                assert_eq!(remote.event(modifier,true),KeyChange::None);
            }
            assert_eq!(remote.held(),vec![modifier]);
            assert_eq!(remote.forwarded_repeats(),0);
            assert_eq!(remote.event(modifier,false),KeyChange::Release);
            assert_eq!(remote.event(modifier,false),KeyChange::None);
            assert_eq!(remote.event(0x41,true),KeyChange::Press);
            assert_eq!(remote.event(0x41,true),KeyChange::Repeat);
            remote.clear();
            assert!(remote.modifier_repeats(now+MODIFIER_REPEAT_INTERVAL*101,false).is_empty());
            assert_eq!(remote.event(0x41,false),KeyChange::None);
        }
    }
    #[test]
    fn waiting_for_remote_grant_keeps_intent_but_focus_ui_and_view_only_release_ownership(){
        let mut capture=Capture::default();capture.request();
        let waiting=Conditions{ready:false,focused:true,view_only:false,local_ui:false};
        assert!(capture.wants_control(waiting));assert!(!capture.active(waiting));
        for paused in [Conditions{focused:false,..waiting},Conditions{local_ui:true,..waiting},Conditions{view_only:true,..waiting}] {assert!(!capture.wants_control(paused));}
        capture.release();assert!(!capture.wants_control(waiting));
    }
    const READY: Conditions = Conditions {
        ready: true,
        focused: true,
        view_only: false,
        local_ui: false,
    };
    #[test]
    fn fullscreen_requests_capture_even_after_explicit_release() {
        let mut capture = Capture::default();
        assert!(!capture.system(READY, true, true));
        // Entering fullscreen and activating the picture use the same request.
        capture.request();
        assert!(capture.system(READY, true, true));
        assert!(capture.active(READY));
        assert!(!capture.system(READY, false, true));
        assert!(!capture.system(READY, true, false));
        capture.release();
        capture.request();
        assert!(capture.system(READY, true, true));
    }
    #[test]
    fn menu_close_focus_return_and_control_recovery_restore_capture() {
        let mut capture = Capture::default();
        capture.request();
        for paused in [
            Conditions {
                local_ui: true,
                ..READY
            },
            Conditions {
                focused: false,
                ..READY
            },
            Conditions {
                ready: false,
                ..READY
            },
            Conditions {
                view_only: true,
                ..READY
            },
        ] {
            assert!(!capture.active(paused));
            assert!(!capture.system(paused, true, true));
            assert!(capture.requested());
            assert!(capture.system(READY, true, true));
        }
        // Overlapping pauses: closing a menu while unfocused does not capture.
        assert!(!capture.system(
            Conditions {
                focused: false,
                local_ui: true,
                ..READY
            },
            true,
            true
        ));
        assert!(!capture.system(
            Conditions {
                focused: false,
                ..READY
            },
            true,
            true
        ));
        assert!(capture.system(READY, true, true));
    }
    #[test]
    fn explicit_release_is_not_undone_by_temporary_ui_transitions() {
        let mut capture = Capture::default();
        capture.request();
        capture.toggle();
        for conditions in [
            READY,
            Conditions {
                local_ui: true,
                ..READY
            },
            Conditions {
                focused: false,
                ..READY
            },
            Conditions {
                ready: false,
                ..READY
            },
            READY,
        ] {
            assert!(!capture.active(conditions));
            assert!(!capture.requested());
        }
        capture.toggle();
        assert!(capture.system(READY, true, true));
        capture.release();
        assert!(!capture.active(READY));
    }
    #[test]
    fn leaving_fullscreen_releases_system_capture_but_preserves_remote_typing() {
        let mut capture = Capture::default();
        capture.request();
        assert!(capture.system(READY, true, true));
        assert!(!capture.system(READY, false, true));
        assert!(capture.active(READY));
        assert!(capture.pointer(READY, false));
        // The setting controls system keys, not ordinary remote text entry.
        assert!(!capture.system(READY, true, false));
        assert!(capture.active(READY));
    }
    #[test]
    fn pointer_hover_cannot_change_keyboard_ownership() {
        let mut capture = Capture::default();
        capture.request();
        // Hover is a pointer-only gate. It is deliberately absent from Conditions.
        for pointer_over_controls in [false, true, true, false] {
            assert_eq!(
                capture.pointer(READY, pointer_over_controls),
                !pointer_over_controls
            );
            assert!(capture.active(READY));
            assert!(capture.system(READY, true, true));
        }
    }
    #[test]
    fn modifier_stays_down_across_repeated_chords_until_its_real_release() {
        for modifier in [0x5b, 0x5c, 0xa4, 0xa5] {
            let mut keys = RemoteKeys::default();
            assert_eq!(keys.event(modifier, true), KeyChange::Press);
            for key in [0x25, 0x27, 9, 9, 0x25] {
                assert_eq!(keys.event(key, true), KeyChange::Press);
                assert_eq!(keys.event(key, false), KeyChange::Release);
                assert_eq!(keys.event(key, false), KeyChange::None);
                assert_eq!(keys.held(), vec![modifier]);
            }
            assert_eq!(keys.event(modifier, false), KeyChange::Release);
            assert_eq!(keys.event(modifier, false), KeyChange::None);
            assert!(keys.is_empty());
        }
    }
    #[test]
    fn typematic_repeats_keep_uus_held_state_alive() {
        use crate::keyboard_capture::{Decision,Keys};
        // Ordinary keys forward Windows repeats; held modifiers use one
        // client-side refresh timer because Windows may stop repeating them.
        for modifier in [0x5b,0x5c,0xa4,0xa5] {
            let mut hook=Keys::new();
            let mut remote=RemoteKeys::default();
            let mut sent=Vec::new();
            let mut accept=|vk,down,previous| {
                match hook.event(vk,down,true,false,previous) {
                    Decision::Remote{key,pressed}=>{
                        if remote.event_key(key,pressed)!=KeyChange::None {sent.push((key.vk,pressed));}
                    },
                    decision=>panic!("captured transition escaped hook: {decision:?}"),
                }
            };
            accept(modifier,true,false);
            for key in [0x25,0x27,9] {
                accept(key,true,false);
                for _ in 0..30 {accept(key,true,true);}
                accept(key,false,true);
            }
            accept(modifier,false,true);
            assert_eq!(sent.iter().filter(|(vk,_)|*vk==modifier).count(),2);
            assert_eq!(sent.iter().filter(|(vk,pressed)|*vk!=modifier&&!pressed).count(),3);
            assert_eq!(remote.forwarded_repeats(),90);
            assert!(remote.is_empty());
        }
        let mut remote=RemoteKeys::default();
        assert_eq!(remote.event(0xa4,true),KeyChange::Press);
        let due=std::time::Instant::now()+MODIFIER_REPEAT_INTERVAL;
        assert_eq!(remote.modifier_repeats(due,true),vec![Key::virtual_key(0xa4)]);
        assert_eq!(remote.modifier_repeats(due,true),Vec::<Key>::new());
        assert_eq!(remote.modifier_repeats(due+MODIFIER_REPEAT_INTERVAL,true),vec![Key::virtual_key(0xa4)]);
        assert_eq!(remote.event(0xa4,true),KeyChange::None);
        assert_eq!(remote.event(0xa4,false),KeyChange::Release);
        assert!(remote.modifier_repeats(due+MODIFIER_REPEAT_INTERVAL*2,true).is_empty());
    }

    #[test]
    fn release_all_has_no_unowned_or_duplicate_modifier_ups() {
        let mut keys = RemoteKeys::default();
        assert!(keys.held().is_empty());
        assert_eq!(keys.event(0x5b, false),KeyChange::None);
        assert_eq!(keys.event(0xa4, true),KeyChange::Press);
        assert_eq!(keys.event(9, true),KeyChange::Press);
        assert_eq!(keys.event(0x5b, true),KeyChange::Press);
        let release = keys.held();
        assert_eq!(release.first(), Some(&9));
        for key in release {
            assert_eq!(keys.event(key, false),KeyChange::Release);
            assert_eq!(keys.event(key, false),KeyChange::None);
        }
        assert!(keys.held().is_empty());
        assert_eq!(keys.event(0x5b, false),KeyChange::None);
        assert_eq!(keys.event(0xa4, false),KeyChange::None);
    }
    #[test]
    fn changing_system_capture_or_resuming_input_does_not_release_held_keys() {
        let mut capture = Capture::default();
        capture.request();
        assert!(!capture.stopped(READY));
        for fullscreen in [false, true, true, false, true] {
            let _ = capture.system(READY, fullscreen, true);
            assert!(!capture.stopped(READY));
        }
        let paused = Conditions {
            focused: false,
            ..READY
        };
        assert!(capture.stopped(paused));
        assert!(!capture.stopped(paused));
        assert!(!capture.stopped(READY));
        capture.release();
        assert!(capture.stopped(READY));
        assert!(!capture.stopped(READY));
    }
}
/// Selectable local overlays borrow the keyboard only after a click. Process
/// event positions in order so a press inside followed by a drag outside
/// keeps ownership, and an outside press, Escape or focus loss returns it.
pub(crate) fn local_selection(
    mut owned: bool,
    bounds: Option<eframe::egui::Rect>,
    focused: bool,
    events: &[eframe::egui::Event],
) -> bool {
    use eframe::egui::{Event, Key};
    let (true, Some(bounds)) = (focused, bounds) else { return false; };
    for event in events {
        match event {
            Event::PointerButton { pos, pressed: true, .. } => owned = bounds.contains(*pos),
            Event::Key { key: Key::Escape, pressed: true, .. } | Event::WindowFocused(false) =>
                owned = false,
            _ => {}
        }
    }
    owned
}

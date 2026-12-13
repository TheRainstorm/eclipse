//! Local shortcuts own their complete key transition, including key-up after
//! Ctrl/Alt are released. Auto-repeat must never toggle a setting repeatedly.
use std::collections::HashSet;
use eframe::egui::{Key, Modifiers};

pub use uu_core::hotkeys::Action;
use uu_core::hotkeys::{Bindings,Modifiers as ChordModifiers};
/// The launcher and its separate panel both receive ordinary key events on
/// Linux. On Windows the global hotkey already owns these transitions.
#[cfg(any(not(windows), test))]
pub(super) fn session_center_pressed(event: &eframe::egui::Event, bindings: &Bindings) -> bool {
    let eframe::egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } = event else {
        return false;
    };
    let chord = ChordModifiers {
        ctrl: modifiers.ctrl, alt: modifiers.alt, shift: modifiers.shift, meta: modifiers.mac_cmd,
    };
    crate::vk_for(*key).and_then(|vk| bindings.find(vk, chord, false, false, false))
        == Some(Action::SessionCenter)
}

#[derive(Debug, PartialEq)]
pub enum KeyAction { Forward, Consumed, Trigger(Action) }
#[derive(Default)]
pub struct Shortcuts { held: HashSet<Key>, bindings:Bindings, blocked:bool }
impl Shortcuts {
    pub fn configure(&mut self,bindings:&Bindings,modifiers:Modifiers) {if self.bindings!=*bindings{self.bindings=bindings.clone();self.blocked=modifiers.any();}}
    pub fn clear(&mut self) { self.held.clear(); }
    pub fn key(&mut self, key: Key, pressed: bool, repeat: bool, modifiers: Modifiers, streaming: bool, nested_passthrough: bool) -> KeyAction {
        if !pressed {
            return if self.held.remove(&key) { KeyAction::Consumed } else { KeyAction::Forward };
        }
        if self.held.contains(&key) { return KeyAction::Consumed; }
        if self.blocked {
            if modifiers.any() {self.held.insert(key);return KeyAction::Consumed;}
            self.blocked=false;
        }
        // If this key was already sent remotely before the chord formed,
        // preserve its repeat/release rather than claiming half a transition.
        if repeat { return KeyAction::Forward; }
        let action=crate::vk_for(key).and_then(|vk|self.bindings.find(vk,ChordModifiers {
            ctrl:modifiers.ctrl,alt:modifiers.alt,shift:modifiers.shift,meta:modifiers.mac_cmd
        },nested_passthrough,streaming,false));
        if let Some(action) = action {
            self.held.insert(key);
            KeyAction::Trigger(action)
        } else { KeyAction::Forward }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_center_uses_fresh_presses_and_the_current_binding() {
        let mut bindings = Bindings::default();
        let key = |key, pressed, repeat| eframe::egui::Event::Key {
            key, physical_key: Some(key), pressed, repeat, modifiers: CHORD,
        };
        assert!(session_center_pressed(&key(Key::J, true, false), &bindings));
        assert!(!session_center_pressed(&key(Key::J, true, true), &bindings));
        assert!(!session_center_pressed(&key(Key::J, false, false), &bindings));
        bindings.set(Action::SessionCenter, vec![uu_core::hotkeys::Chord::ctrl_alt(0x4b)]);
        assert!(!session_center_pressed(&key(Key::J, true, false), &bindings));
        assert!(session_center_pressed(&key(Key::K, true, false), &bindings));
    }

    #[test]
    fn boss_key_owns_repeat_and_release_after_hiding_and_leaving_the_stream() {
        let mut keys=Shortcuts::default();
        assert_eq!(keys.key(Key::B,true,false,CHORD,true,true),KeyAction::Trigger(Action::BossKey));
        assert_eq!(keys.key(Key::B,true,true,Modifiers::NONE,false,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::B,false,false,Modifiers::NONE,false,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::B,true,false,CHORD,false,false),KeyAction::Trigger(Action::BossKey));
    }
    #[test]
    fn boss_key_can_be_repeatedly_toggled_while_holding_ctrl_alt() {
        let mut keys=Shortcuts::default();
        assert_eq!(keys.key(Key::B,true,false,CHORD,true,true),KeyAction::Trigger(Action::BossKey));
        assert_eq!(keys.key(Key::B,true,true,CHORD,true,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::B,false,false,CHORD,true,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::B,true,false,CHORD,true,true),KeyAction::Trigger(Action::BossKey));
    }
    #[test]
    fn vsync_toggle_owns_repeat_and_release_across_capture_and_nested_changes() {
        let mut keys=Shortcuts::default();
        assert_eq!(keys.key(Key::V,true,false,CHORD,true,false),KeyAction::Trigger(Action::Vsync));
        assert_eq!(keys.key(Key::V,true,true,Modifiers::NONE,false,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::V,false,false,Modifiers::NONE,false,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::V,true,false,CHORD,true,true),KeyAction::Forward);
        assert_eq!(keys.key(Key::V,false,false,CHORD,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::V,true,false,Modifiers::NONE,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::V,true,true,CHORD,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::V,false,false,CHORD,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::V,true,false,CHORD,true,false),KeyAction::Trigger(Action::Vsync));
        keys.clear();
        assert_eq!(keys.key(Key::V,true,false,CHORD,true,false),KeyAction::Trigger(Action::Vsync));
    }
    #[test]
    fn navigation_owns_repeat_and_release_after_leaving_the_stream() {
        let modifiers=Modifiers{ctrl:true,alt:true,..Modifiers::NONE};
        let mut keys=Shortcuts::default();
        assert_eq!(keys.key(Key::ArrowRight,true,false,Modifiers::NONE,true,false),KeyAction::Forward);
        // A held arrow keeps its original recipient when modifiers are pressed.
        assert_eq!(keys.key(Key::ArrowRight,true,true,modifiers,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::ArrowRight,false,false,modifiers,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::ArrowRight,true,false,modifiers,true,false),KeyAction::Trigger(Action::NextDisplay));
        assert_eq!(keys.key(Key::ArrowRight,true,true,Modifiers::NONE,false,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::ArrowRight,false,false,Modifiers::NONE,false,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::ArrowRight,true,false,modifiers,false,false),KeyAction::Forward);
    }
    const CHORD: Modifiers = Modifiers { ctrl: true, alt: true, ..Modifiers::NONE };
    #[test]
    fn rebound_shortcuts_keep_old_release_and_do_not_repeat_or_steal_a_held_chord() {
        let mut keys=Shortcuts::default();
        assert_eq!(keys.key(Key::S,true,false,CHORD,true,false),KeyAction::Trigger(Action::Stats));
        let mut bindings=Bindings::default();bindings.set(Action::Stats,vec![uu_core::hotkeys::Chord::ctrl_alt(0x41)]);
        keys.configure(&bindings,CHORD);
        assert_eq!(keys.key(Key::S,false,false,Modifiers::NONE,true,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::A,true,false,CHORD,true,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::A,false,false,Modifiers::NONE,true,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::S,true,false,Modifiers::NONE,true,false),KeyAction::Forward);
        assert_eq!(keys.key(Key::A,true,false,CHORD,true,false),KeyAction::Trigger(Action::Stats));
        assert_eq!(keys.key(Key::A,true,true,CHORD,true,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::A,false,false,Modifiers::NONE,true,false),KeyAction::Consumed);
        assert_eq!(keys.key(Key::S,true,false,CHORD,true,false),KeyAction::Forward);
    }
    #[test]
    fn stats_toggle_once_and_owns_release_even_after_modifiers_are_up() {
        let mut keys = Shortcuts::default();
        assert_eq!(keys.key(Key::S, true, false, CHORD, true, false), KeyAction::Trigger(Action::Stats));
        assert_eq!(keys.key(Key::S, true, true, CHORD, true, false), KeyAction::Consumed);
        assert_eq!(keys.key(Key::S, false, false, Modifiers::NONE, true, false), KeyAction::Consumed);
        assert_eq!(keys.key(Key::S, true, false, CHORD, true, false), KeyAction::Trigger(Action::Stats));
    }
    #[test]
    fn remote_key_held_before_chord_keeps_its_release() {
        let mut keys = Shortcuts::default();
        assert_eq!(keys.key(Key::S, true, false, Modifiers::NONE, true, false), KeyAction::Forward);
        assert_eq!(keys.key(Key::S, true, true, CHORD, true, false), KeyAction::Forward);
        assert_eq!(keys.key(Key::S, false, false, CHORD, true, false), KeyAction::Forward);
    }
    #[test]
    fn exit_and_fullscreen_alias_own_repeat_and_release() {
        for (key, expected) in [(Key::Q, Action::Exit), (Key::X, Action::Fullscreen), (Key::Z, Action::Capture),
            (Key::P, Action::MouseMode), (Key::C, Action::CursorMode)] {
            let mut keys = Shortcuts::default();
            assert_eq!(keys.key(key, true, false, CHORD, true, false), KeyAction::Trigger(expected));
            assert_eq!(keys.key(key, true, true, CHORD, true, false), KeyAction::Consumed);
            assert_eq!(keys.key(key, false, false, Modifiers::NONE, true, false), KeyAction::Consumed);
        }
        assert_eq!(Shortcuts::default().key(Key::Q, true, false, CHORD, false, false), KeyAction::Forward);
        for key in [Key::P,Key::C] {
            assert_eq!(Shortcuts::default().key(key,true,false,CHORD,false,false),KeyAction::Forward);
            assert_eq!(Shortcuts::default().key(key,true,false,Modifiers::CTRL,true,false),KeyAction::Forward);
        }
    }
    #[test]
    fn local_desktop_escape_remains_local_in_nested_mode_and_owns_its_release() {
        let mut keys=Shortcuts::default();
        assert_eq!(keys.key(Key::D,true,false,CHORD,true,true),KeyAction::Trigger(Action::ToggleLocal));
        assert_eq!(keys.key(Key::D,true,true,CHORD,true,true),KeyAction::Consumed);
        assert_eq!(keys.key(Key::D,false,false,Modifiers::NONE,true,true),KeyAction::Consumed);
        assert_eq!(Shortcuts::default().key(Key::D,true,false,Modifiers::NONE,true,false),KeyAction::Forward);
    }
    #[test]
    fn ordinary_remote_keys_and_f1_are_preserved() {
        let mut keys = Shortcuts::default();
        assert_eq!(keys.key(Key::S, true, false, Modifiers::CTRL, true, false), KeyAction::Forward);
        assert_eq!(keys.key(Key::F1, true, false, Modifiers::NONE, true, false), KeyAction::Forward);
        assert_eq!(keys.key(Key::S, true, false, CHORD, false, false), KeyAction::Forward);
        assert_eq!(keys.key(Key::F, true, false, CHORD, false, false), KeyAction::Trigger(Action::Fullscreen));
    }
    #[test]
    fn f12_toggles_nested_shortcuts_and_passthrough_forwards_other_chords() {
        let mut keys = Shortcuts::default();
        assert_eq!(
            keys.key(Key::F12, true, false, CHORD, true, false),
            KeyAction::Trigger(Action::ToggleNested)
        );
        assert_eq!(keys.key(Key::F12, true, true, CHORD, true, false), KeyAction::Consumed);
        assert_eq!(keys.key(Key::F12, false, false, Modifiers::NONE, true, false), KeyAction::Consumed);
        assert_eq!(
            Shortcuts::default().key(Key::S, true, false, CHORD, true, true),
            KeyAction::Forward
        );
        assert_eq!(
            Shortcuts::default().key(Key::F12, true, false, CHORD, true, true),
            KeyAction::Trigger(Action::ToggleNested)
        );
    }

    #[test]
    fn mute_menu_and_remote_hdr_are_distinct_and_toggle_only_on_first_press() {
        for (key, action) in [(Key::M, Action::Mute), (Key::H, Action::Menu), (Key::R, Action::RemoteHdr)] {
            let mut keys = Shortcuts::default();
            assert_eq!(keys.key(key, true, false, CHORD, true, false), KeyAction::Trigger(action));
            assert_eq!(keys.key(key, true, true, Modifiers::NONE, true, false), KeyAction::Consumed);
            assert_eq!(keys.key(key, false, false, Modifiers::NONE, false, false), KeyAction::Consumed);
            assert_eq!(keys.key(key, true, false, CHORD, false, false), KeyAction::Forward);
        }
    }
}

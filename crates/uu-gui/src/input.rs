//! Forward physical transitions rather than synthesizing clicks on release.
use eframe::egui::{self, Event, PointerButton, Rect};
use std::time::{Duration, Instant};
use uu_core::native_input::{InputCommand as I,MouseButton};

#[derive(Default)]
pub struct RemotePointer {
    held: [bool; 5],
    scroll: egui::Vec2,
    last: Option<PointerAction>,
    crossed: bool,
    motion: egui::Vec2,
    activation: Option<ActivationDrag>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct DragOrigin {
    pub surface: uuid::Uuid,
    pub draw: Rect,
    pub viewport: Option<Rect>,
    pub pixels_per_point: f32,
}

struct ActivationDrag {
    origin: DragOrigin,
    button: PointerButton,
    down: egui::Pos2,
    latest: egui::Pos2,
    started: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DragPoint {
    pub surface: uuid::Uuid,
    pub x: u16,
    pub y: u16,
}

pub(crate) enum DragHit {
    Origin,
    Surface(DragPoint),
    Outside,
}

/// Every action, including movement over a sibling, goes through the window
/// that sent the original down, so movement and button up share one FIFO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerAction {
    Input(I),
    Drag(DragPoint),
}

fn button(button: PointerButton) -> (usize, MouseButton) {
    match button {
        PointerButton::Primary => (0, MouseButton::Left),
        PointerButton::Secondary => (1, MouseButton::Right),
        PointerButton::Middle => (2, MouseButton::Middle),
        PointerButton::Extra1 => (3, MouseButton::Back),
        PointerButton::Extra2 => (4, MouseButton::Forward),
    }
}

impl RemotePointer {
    pub fn release_all(&mut self, _screen: u32) -> Vec<I> {
        self.activation = None;
        self.last = None;
        self.crossed = false;
        self.scroll = egui::Vec2::ZERO;
        self.motion = egui::Vec2::ZERO;
        self.held
            .iter_mut()
            .zip([MouseButton::Left,MouseButton::Right,MouseButton::Middle,MouseButton::Back,MouseButton::Forward])
            .filter_map(|(held, button)| {
                std::mem::take(held)
                    .then_some(I::Button{button,pressed:false})
            })
            .collect()
    }

    pub fn holding(&self) -> bool {
        self.held.contains(&true)
    }

    pub fn gesture_active(&self) -> bool {
        self.holding() || self.activation.is_some()
    }

    /// Preserve a still-held first press while the focus request is in flight.
    /// As with the native input queue, discard gestures older than 250 ms.
    pub fn wait_for_grant(&mut self, events: &[Event], origin: DragOrigin, blocked: &[Rect], now: Instant) {
        self.validate_activation(origin, blocked, now);
        for event in events {
            match event {
                Event::PointerButton { pos, button, pressed: true, .. }
                    if self.activation.is_none() && origin.draw.contains(*pos) && !blocked.iter().any(|r| r.contains(*pos)) => {
                    self.activation = Some(ActivationDrag { origin, button: *button, down: *pos, latest: *pos, started: now });
                }
                Event::PointerButton { button, pressed: false, .. } if self.activation.as_ref().is_some_and(|drag| drag.button == *button) => {
                    self.activation = None;
                }
                Event::PointerMoved(pos) => {
                    if let Some(drag) = &mut self.activation { drag.latest = *pos; }
                }
                _ => {}
            }
        }
    }

    fn validate_activation(&mut self, origin: DragOrigin, blocked: &[Rect], now: Instant) {
        if self.activation.as_ref().is_some_and(|drag| drag.origin != origin
            || now.duration_since(drag.started) > Duration::from_millis(250)
            || blocked.iter().any(|r| r.contains(drag.down))) {
            self.activation = None;
        }
    }

    pub fn resume_drag(&mut self, events: &[Event], origin: DragOrigin, blocked: &[Rect],
        now: Instant, still_held: impl FnOnce(PointerButton) -> bool,
        mut target_at: impl FnMut(egui::Pos2) -> DragHit) -> Vec<PointerAction> {
        self.validate_activation(origin, blocked, now);
        let Some(drag) = self.activation.take() else { return Vec::new(); };
        if events.iter().any(|ev| matches!(ev, Event::PointerButton { button, pressed: false, .. } if *button == drag.button))
            || !still_held(drag.button) || !matches!(target_at(drag.down), DragHit::Origin) {
            return Vec::new();
        }
        // One actual down and the latest waiting position, ahead of this
        // frame's new events. Never replay a completed click or a motion trail.
        let mut resumed = Vec::new();
        let position = self.position(drag.down, origin.draw, false, &mut target_at).unwrap();
        resumed.push(position);
        self.last = Some(position);
        let (index, button) = button(drag.button);
        self.held[index] = true;
        resumed.push(PointerAction::Input(I::Button { button, pressed: true }));
        if drag.latest != drag.down {
            if let Some(point) = self.position(drag.latest, origin.draw, true, &mut target_at) {
                resumed.push(point);
                self.last = Some(point);
            }
        }
        resumed
    }

    pub fn cancel_activation(&mut self) { self.activation = None; }

    pub fn events_relative(&mut self, events: &[Event]) -> Vec<PointerAction> {
        self.collect(events, Rect::EVERYTHING, None, &[], true, false, |_| DragHit::Origin)
    }

    pub fn desktop_events(
        &mut self, events: &[Event], draw: Rect, pointer: Option<egui::Pos2>,
        blocked: &[Rect], has_targets: bool, target_at: impl FnMut(egui::Pos2) -> DragHit,
    ) -> Vec<PointerAction> {
        self.collect(events, draw, pointer, blocked, false, has_targets, target_at)
    }

    fn collect(
        &mut self, events: &[Event], draw: Rect, pointer: Option<egui::Pos2>,
        blocked: &[Rect], relative: bool, has_targets: bool, mut target_at: impl FnMut(egui::Pos2) -> DragHit,
    ) -> Vec<PointerAction> {
        use PointerAction::Input;
        let mut out = Vec::new();
        let over_picture = |pos| draw.contains(pos) && !blocked.iter().any(|r| r.contains(pos));
        for event in events {
            match event {
                Event::MouseMoved(delta) if relative && delta.is_finite() => {
                    self.motion+=*delta;
                    let x=self.motion.x.trunc().clamp(-32767.0,32767.0) as i32;
                    let y=self.motion.y.trunc().clamp(-32767.0,32767.0) as i32;
                    self.motion-=egui::vec2(x as f32,y as f32);
                    if x!=0 || y!=0 {out.push(Input(I::Relative{dx:x as i16,dy:y as i16}));}
                }
                Event::PointerMoved(pos) if !relative => {
                    if self.holding() || over_picture(*pos) {
                        if let Some(action) = self.position(*pos, draw, has_targets, &mut target_at) {
                            if self.last != Some(action) {
                                out.push(action);
                                self.last = Some(action);
                            }
                        }
                    }
                }
                Event::PointerButton { pos, button: raw, pressed, .. } => {
                    let (index, button) = button(*raw);
                    if self.held[index] == *pressed {
                        continue;
                    }
                    if *pressed && !relative && !over_picture(*pos) {
                        continue;
                    }
                    if !relative {
                        if let Some(action) = self.position(*pos, draw, has_targets, &mut target_at) {
                            out.push(action);
                            self.last = Some(action);
                        }
                    }
                    self.held[index] = *pressed;
                    out.push(Input(I::Button { button, pressed: *pressed }));
                    if !self.holding() {
                        self.crossed = false;
                    }
                }
                Event::MouseWheel { unit, delta, .. }
                    if relative || pointer.is_some_and(over_picture) =>
                {
                    let factor = match unit {
                        egui::MouseWheelUnit::Line => 120.0,
                        egui::MouseWheelUnit::Point => 2.4,
                        egui::MouseWheelUnit::Page => 360.0,
                    };
                    self.scroll += *delta * factor;
                    let (x, y) = (self.scroll.x.trunc() as i32, self.scroll.y.trunc() as i32);
                    self.scroll -= egui::vec2(x as f32, y as f32);
                    if x != 0 || y != 0 {
                        out.push(Input(I::Wheel{dx:x.clamp(i16::MIN as i32,i16::MAX as i32) as i16,dy:y.clamp(i16::MIN as i32,i16::MAX as i32) as i16}));
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn position(
        &mut self, pos: egui::Pos2, draw: Rect, has_targets: bool,
        target_at: &mut impl FnMut(egui::Pos2) -> DragHit,
    ) -> Option<PointerAction> {
        if self.holding() {
            if has_targets {
                match target_at(pos) {
                    DragHit::Surface(point) => {
                        self.crossed = true;
                        return Some(PointerAction::Drag(point));
                    }
                    DragHit::Outside => return None,
                    DragHit::Origin => {}
                }
            }
            // In a gap, or if the destination just closed, keep the last
            // remote position. Button-up must not warp back to the origin.
            if !draw.contains(pos) && (has_targets || self.crossed) {
                return None;
            }
        }
        let norm = |offset: f32, length: f32| ((offset / length).clamp(0.0, 1.0) * 65535.).round() as u16;
        Some(PointerAction::Input(I::Absolute {
            x: norm(pos.x - draw.left(), draw.width()),
            y: norm(pos.y - draw.top(), draw.height()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn inputs(actions: Vec<PointerAction>) -> Vec<I> {
        actions.into_iter().map(|action| match action {
            PointerAction::Input(command) => command,
            other => panic!("unexpected sibling movement {other:?}"),
        }).collect()
    }
    impl RemotePointer {
        fn events(&mut self, events: &[Event], draw: Rect, pointer: Option<egui::Pos2>, _screen: u32) -> Vec<I> {
            inputs(self.desktop_events(events, draw, pointer, &[], false, |_| DragHit::Origin))
        }
    }
    fn transition(pos: egui::Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Middle,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }
    #[test]
    fn focus_grant_continues_only_a_fresh_still_held_physical_drag() {
        let draw = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(100., 100.));
        let origin = DragOrigin { surface: uuid::Uuid::new_v4(), draw, viewport: Some(draw), pixels_per_point: 1.0 };
        let target = DragPoint { surface: uuid::Uuid::new_v4(), x: 14, y: 23 };
        let down = egui::pos2(20., 50.);
        let dest = egui::pos2(180., 50.);
        let route = |pos| if pos == dest {DragHit::Surface(target)} else {DragHit::Origin};
        let now = Instant::now();
        let waiting = || {
            let mut mouse = RemotePointer::default();
            mouse.wait_for_grant(&[transition(down, true), Event::PointerMoved(dest)], origin, &[], now);
            assert!(!mouse.holding());
            mouse
        };
        let mut mouse = waiting();
        assert_eq!(mouse.resume_drag(&[], origin, &[], now, |_| true, route), [
            PointerAction::Input(I::Absolute {x:13107, y:32768}),
            PointerAction::Input(I::Button {button:MouseButton::Middle, pressed:true}),
            PointerAction::Drag(target),
        ]);
        assert!(mouse.holding());
        for (events, changed, time, held) in [
            (vec![transition(dest, false)], origin, now, true),
            (vec![], origin, now, false),
            (vec![], DragOrigin { surface:uuid::Uuid::new_v4(), ..origin }, now, true),
            (vec![], DragOrigin { pixels_per_point:1.5, ..origin }, now, true),
            (vec![], origin, now + Duration::from_millis(251), true),
        ] {
            let mut mouse = waiting();
            assert!(mouse.resume_drag(&events, changed, &[], time, |_| held, route).is_empty());
            assert!(!mouse.gesture_active());
        }
        let mut mouse = waiting();
        mouse.wait_for_grant(&[transition(dest, false)], origin, &[], now);
        assert!(mouse.resume_drag(&[], origin, &[], now, |_| true, route).is_empty());
        let mut mouse = waiting();
        mouse.release_all(0);
        assert!(mouse.resume_drag(&[], origin, &[], now, |_| true, route).is_empty());
    }
    #[test]
    fn captured_drag_crosses_both_ways_and_drops_via_the_original_button() {
        use PointerAction::{Drag, Input};
        let mut pointer = RemotePointer::default();
        let draw = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(100., 100.));
        let origin = egui::pos2(50., 50.);
        let gap = egui::pos2(103., 50.);
        let destination = egui::pos2(180., 50.);
        let on_other = DragPoint { surface: uuid::Uuid::new_v4(), x: 32768, y: 32768 };
        let events = [
            Event::PointerMoved(destination), transition(origin, true),
            Event::PointerMoved(gap), Event::PointerMoved(egui::pos2(60., 50.)),
            Event::PointerGone, Event::PointerMoved(destination),
            Event::PointerMoved(origin), Event::PointerMoved(destination), transition(destination, false),
        ];
        let actions = pointer.desktop_events(&events, draw, None, &[], true, |pos| {
            if pos == destination {
                DragHit::Surface(on_other)
            } else if pos == origin {
                DragHit::Origin
            } else {
                // Includes an unrelated local window covering the source.
                DragHit::Outside
            }
        });
        let center = Input(I::Absolute { x: 32768, y: 32768 });
        assert_eq!(actions, [
            center, Input(I::Button {button: MouseButton::Middle, pressed: true}),
            Drag(on_other), center, Drag(on_other), Drag(on_other),
            Input(I::Button {button: MouseButton::Middle, pressed: false}),
        ]);
        assert!(!pointer.holding());
        assert!(pointer.release_all(1).is_empty());
    }
    #[test]
    fn closing_the_destination_mid_drag_releases_at_the_last_position() {
        let mut pointer = RemotePointer::default();
        let draw = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(100., 100.));
        let origin = egui::pos2(5., 5.);
        let destination = egui::pos2(150., 50.);
        let target = DragPoint { surface: uuid::Uuid::new_v4(), x: 512, y: 512 };
        pointer.desktop_events(&[transition(origin, true), Event::PointerMoved(destination)], draw, None, &[], true, |_| DragHit::Surface(target));
        let up = pointer.desktop_events(&[transition(destination, false)], draw, None, &[], false, |_| DragHit::Origin);
        assert_eq!(up, [PointerAction::Input(I::Button {button: MouseButton::Middle, pressed: false})]);
        assert!(pointer.desktop_events(&[transition(origin, true)], draw, None, &[draw], true, |_| DragHit::Surface(target)).is_empty());
        assert!(pointer.release_all(1).is_empty());
    }
    #[test]
    fn relative_uses_raw_motion_once_keeps_fraction_and_never_repositions_on_button() {
        let mut pointer=RemotePointer::default();
        let events=[Event::PointerMoved(egui::pos2(500.0,200.0)),Event::MouseMoved(egui::vec2(1.25,-2.5)),transition(egui::pos2(1.0,2.0),true)];
        let out=inputs(pointer.events_relative(&events));
        assert_eq!(out.len(),2);assert_eq!(out[0],I::Relative{dx:1,dy:-2});
        assert_eq!(out[1],I::Button{button:MouseButton::Middle,pressed:true});
        let out=inputs(pointer.events_relative(&[Event::MouseMoved(egui::vec2(0.75,-0.5))]));
        assert_eq!(out[0],I::Relative{dx:1,dy:-1});
        assert_eq!(pointer.release_all(42)[0],I::Button{button:MouseButton::Middle,pressed:false});
    }
    #[test]
    fn middle_hold_drag_and_release_outside_are_preserved() {
        let mut input = RemotePointer::default();
        let draw = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0));
        let first = input.events(&[transition(egui::pos2(40.0, 50.0), true)], draw, None, 1);
        assert_eq!(
            first[1],
            I::Button{button:MouseButton::Middle,pressed:true}
        );
        assert_eq!(first.len(), 2); // No premature release.
        let drag = input.events(
            &[Event::PointerMoved(egui::pos2(120.0, 60.0))],
            draw,
            None,
            1,
        );
        assert!(matches!(drag[0],I::Absolute{x:65535,..}));
        let release = input.events(&[transition(egui::pos2(120.0, 60.0), false)], draw, None, 1);
        assert_eq!(release[1],I::Button{button:MouseButton::Middle,pressed:false});
        assert!(input.release_all(1).is_empty());
    }
    #[test]
    fn focus_loss_releases_held_buttons_once_and_black_bars_ignore_presses() {
        let mut input = RemotePointer::default();
        let draw = Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(100.0, 100.0));
        assert!(input
            .events(&[transition(egui::Pos2::ZERO, true)], draw, None, 1)
            .is_empty());
        input.events(&[transition(egui::pos2(50.0, 50.0), true)], draw, None, 1);
        assert_eq!(input.release_all(1).len(), 1);
        assert!(input.release_all(1).is_empty());
    }
}

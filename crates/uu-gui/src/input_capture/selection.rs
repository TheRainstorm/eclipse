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
    let (true, Some(bounds)) = (focused, bounds) else {
        return false;
    };
    for event in events {
        match event {
            Event::PointerButton {
                pos, pressed: true, ..
            } => owned = bounds.contains(*pos),
            Event::Key {
                key: Key::Escape,
                pressed: true,
                ..
            }
            | Event::WindowFocused(false) => owned = false,
            _ => {}
        }
    }
    owned
}

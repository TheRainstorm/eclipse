//! A plain Escape belongs to a single local layer. Native egui popups and
//! shortcut recording have their own handlers; never consume a stream key here.
use eframe::egui::{self, Context, Id, Key, Order};

pub(crate) fn take(ctx: &Context, owner: Option<Id>) -> bool {
    let pressed = ctx.input(|i| {
        i.focused
            && i.events.iter().any(|event| {
                matches!(
                    event, egui::Event::Key {
                        key: Key::Escape, pressed: true, repeat: false, modifiers, ..
                    } if modifiers.is_none()
                )
            })
    });
    if !pressed || crate::shortcuts_ui::recording(ctx) {
        return false;
    }
    let owns = ctx.memory(|memory| {
        if memory.any_popup_open() {
            return false;
        }
        // Layers are ordered back to front within each paint order. Include
        // the last frame so the page cannot close underneath a retiring menu.
        let top = memory
            .layer_ids()
            .filter(|layer| {
                matches!(layer.order, Order::Middle | Order::Foreground)
                    && memory.areas().is_visible(layer)
            })
            .max_by_key(|layer| layer.order);
        top.map(|layer| layer.id) == owner
    });
    if owns && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
        ctx.request_repaint();
        return true;
    }
    false
}

/// Use the same close path as the title-bar button. Each form remains
/// responsible for deciding whether an operation in progress can be dismissed.
pub(crate) fn window<'a>(
    ctx: &Context,
    id: impl Into<Id>,
    title: impl Into<egui::WidgetText>,
    open: &'a mut bool,
) -> egui::Window<'a> {
    let id = id.into();
    if *open && take(ctx, Some(id)) {
        *open = false;
    }
    egui::Window::new(title).id(id).open(open)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(ctx: &Context, modifiers: egui::Modifiers, focused: bool) -> bool {
        let mut taken = false;
        let _ = ctx.run(
            egui::RawInput {
                focused,
                events: vec![egui::Event::Key {
                    key: Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            },
            |ctx| {
                taken = take(ctx, None);
                assert!(!take(ctx, None), "one press cannot also dismiss a parent");
            },
        );
        taken
    }

    #[test]
    fn back_only_takes_an_unmodified_focused_edge_outside_popups() {
        let ctx = Context::default();
        assert!(press(&ctx, egui::Modifiers::NONE, true));
        assert!(
            !press(&ctx, egui::Modifiers::NONE, true),
            "holding Escape must not traverse pages"
        );
        assert!(!press(&Context::default(), egui::Modifiers::SHIFT, true));
        assert!(!press(&Context::default(), egui::Modifiers::NONE, false));
        let ctx = Context::default();
        ctx.memory_mut(|m| m.open_popup(Id::new("choices")));
        assert!(!press(&ctx, egui::Modifiers::NONE, true));
    }
}

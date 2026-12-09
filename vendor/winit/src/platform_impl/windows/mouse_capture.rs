use crate::event::MouseButton;

#[derive(Clone, Default)]
pub(super) struct MouseCapture {
    held: Vec<MouseButton>,
    interrupted: Vec<MouseButton>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CaptureChange {
    Acquire,
    Keep,
    Release,
    Unowned,
    AlreadyReleased,
}

impl MouseCapture {
    /// Commit the button transition before the reentrant Win32 capture call.
    pub(super) fn button(&mut self, button: MouseButton, down: bool) -> CaptureChange {
        if down {
            self.interrupted.retain(|&b| b != button);
            if self.held.contains(&button) {
                return CaptureChange::Keep;
            }
            let first = self.held.is_empty();
            self.held.push(button);
            if first { CaptureChange::Acquire } else { CaptureChange::Keep }
        } else if let Some(index) = self.held.iter().position(|&held| held == button) {
            self.held.remove(index);
            if self.held.is_empty() { CaptureChange::Release } else { CaptureChange::Keep }
        } else if let Some(index) = self.interrupted.iter().position(|&retired| retired == button) {
            self.interrupted.remove(index);
            CaptureChange::AlreadyReleased
        } else {
            CaptureChange::Unowned
        }
    }

    pub(super) fn interrupt(&mut self) -> Vec<MouseButton> {
        self.interrupted.extend_from_slice(&self.held);
        std::mem::take(&mut self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::{CaptureChange::*, MouseCapture};
    use crate::event::MouseButton::{Left, Right};

    #[test]
    fn final_up_consumes_ownership_before_capture_changed_reenters() {
        let mut capture = MouseCapture::default();
        assert_eq!(capture.button(Left, true), Acquire);
        assert_eq!(capture.button(Right, true), Keep);
        assert_eq!(capture.button(Left, false), Keep);
        assert_eq!(capture.button(Right, false), Release);
        assert!(capture.interrupt().is_empty());
    }

    #[test]
    fn stolen_capture_releases_each_owned_button_once_and_allows_a_new_drag() {
        let mut capture = MouseCapture::default();
        assert_eq!(capture.button(Left, true), Acquire);
        assert_eq!(capture.button(Left, true), Keep);
        assert_eq!(capture.button(Right, true), Keep);
        assert_eq!(capture.interrupt(), [Left, Right]);
        assert!(capture.interrupt().is_empty());
        assert_eq!(capture.button(Left, false), AlreadyReleased);
        assert_eq!(capture.button(Left, true), Acquire);
        assert_eq!(capture.button(Right, true), Keep);
        assert_eq!(capture.button(Right, false), Keep);
        assert_eq!(capture.button(Left, false), Release);
        assert_eq!(capture.button(Right, false), Unowned);
    }
}

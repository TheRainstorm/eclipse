//! Inter-frame observations on the duplication owner. DXGI still decides
//! whether a separate cursor exists, what it looks like and when it retires.
use super::{Snapshot, Stream};
use crate::{DesktopMapping, DesktopRect};
use std::time::{Duration, Instant};

/// GetCursorInfo reports the physical hotspot in virtual desktop coordinates.
/// Do not export a point on another monitor, even when the bitmap straddles it.
pub(crate) struct Observation {
    pub handle: usize,
    pub screen: [i32; 2],
    pub qpc: u64,
}

impl Observation {
    fn top_left(&self, output: DesktopRect, cursor: &Snapshot) -> Option<[i32; 2]> {
        let [hx, hy] = cursor.shape.as_ref()?.description.hotspot;
        let x = self.screen[0].checked_sub(output.x)?;
        let y = self.screen[1].checked_sub(output.y)?;
        (self.handle != 0
            && self.qpc != 0
            && cursor.position.is_some()
            && cursor.desktop == [output.width, output.height]
            && x >= 0
            && y >= 0
            && (x as u32) < output.width
            && (y as u32) < output.height)
            .then(|| [x - hx, y - hy])
    }
}

#[derive(Default)]
pub(crate) struct Tracker {
    handle: Option<usize>,
    observed_at: u64,
    next_read: Option<Instant>,
}

impl Tracker {
    /// A queued duplication update can predate an inter-frame observation.
    /// Never defer a hide or a geometry change. Animated cursors can
    /// replace their pixels on every tick without moving their hotspot.
    pub fn reconcile(
        &mut self,
        previous: &Snapshot,
        position: Option<[i32; 2]>,
        description: Option<super::Description>,
        mouse_qpc: i64,
    ) -> Option<[i32; 2]> {
        let changed = description.is_some_and(|next| {
            previous
                .shape
                .as_ref()
                .is_none_or(|s| s.description != next)
        });
        if position.is_none() || previous.position.is_none() || changed {
            *self = Self::default();
        } else if mouse_qpc > 0 && mouse_qpc as u64 <= self.observed_at {
            return previous.position;
        }
        position
    }

    /// Bind an OS cursor handle only when the two independent APIs agree on
    /// the visible shape's origin. Other drivers keep ordinary DXGI delivery.
    pub fn bind(
        &mut self,
        output: DesktopRect,
        stream: &Stream,
        read: impl FnOnce() -> Option<Observation>,
    ) {
        if self.handle.is_some() {
            return;
        }
        let cursor = stream.snapshot();
        if cursor.position.is_none() || cursor.shape.is_none() {
            return;
        }
        if let Some(sample) = read() {
            if sample.top_left(output, &cursor) == cursor.position {
                self.handle = Some(sample.handle);
                self.observed_at = sample.qpc;
            }
        }
    }

    // SendInput returns before Windows necessarily moves the pointer. If the
    // first read still sees the same position, allow one bounded follow-up.
    fn observe(&mut self, output: DesktopRect, stream: &Stream, sample: Observation) -> bool {
        if self.handle != Some(sample.handle) {
            self.handle = None;
            return false;
        }
        let cursor = stream.snapshot();
        let Some(position) = sample.top_left(output, &cursor) else {
            return false;
        };
        if sample.qpc <= self.observed_at {
            return false;
        }
        self.observed_at = sample.qpc;
        if cursor.position == Some(position) {
            return true;
        }
        stream.update(cursor.desktop, Some(position), None);
        false
    }

    pub fn pace(
        &mut self,
        deadline: Instant,
        mapping: &DesktopMapping,
        output: DesktopRect,
        stream: &Stream,
        mut read: impl FnMut() -> Option<Observation>,
    ) {
        let mut retry = false;
        while self.handle.is_some()
            && Instant::now() < deadline
            && !stream.0.subscribers.lock().unwrap().is_empty()
        {
            if !retry && !mapping.wait_for_pointer_motion(deadline) {
                break;
            }
            if let Some(next) = self.next_read {
                sleep_until(next.min(deadline));
            }
            let now = Instant::now();
            if now >= deadline || mapping.live_revision().is_none() {
                break;
            }
            // Bound work even for high-polling-rate mice. Nothing here owns
            // a duplication lease, device lock or input mapping guard.
            self.next_read = Some(now + Duration::from_millis(1));
            let Some(sample) = read() else { break };
            let unchanged = self.observe(output, stream, sample);
            retry = !retry && unchanged;
        }
        sleep_until(deadline);
    }
}

fn sleep_until(deadline: Instant) {
    if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
        std::thread::sleep(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::{Description, Shape};

    const OUTPUT: DesktopRect = DesktopRect {
        x: -1920,
        y: 40,
        width: 1920,
        height: 1080,
    };

    fn sample(x: i32, qpc: u64) -> Observation {
        Observation {
            handle: 100,
            screen: [OUTPUT.x + x, OUTPUT.y + 2],
            qpc,
        }
    }

    fn visible() -> Stream {
        let stream = Stream::default();
        let shape = Shape {
            description: Description {
                kind: 2,
                width: 4,
                height: 4,
                pitch: 16,
                hotspot: [1, 2],
            },
            data: vec![0; 64],
        };
        stream.update([1920, 1080], Some([0, 0]), Some(shape));
        stream
    }

    #[test]
    fn only_a_matching_visible_pointer_can_advance_inside_this_output() {
        let stream = visible();
        let mut tracker = Tracker::default();
        tracker.bind(OUTPUT, &stream, || Some(sample(2, 1)));
        assert!(tracker.handle.is_none());
        tracker.bind(OUTPUT, &stream, || Some(sample(1, 2)));
        let original = stream.snapshot();
        for invalid in [
            sample(-1, 3),
            sample(1920, 4),
            sample(3, 0),
            Observation {
                screen: [i32::MAX, i32::MIN],
                ..sample(3, 5)
            },
        ] {
            tracker.observe(OUTPUT, &stream, invalid);
        }
        assert_eq!(stream.snapshot().revision, original.revision);
        tracker.observe(OUTPUT, &stream, sample(0, 6));
        let edge = stream.snapshot();
        assert_eq!(edge.position, Some([-1, 0]));
        assert_eq!(edge.shape_id, original.shape_id);
        tracker.observe(
            OUTPUT,
            &stream,
            Observation {
                handle: 101,
                ..sample(4, 7)
            },
        );
        assert!(tracker.handle.is_none());
        assert_eq!(stream.snapshot().revision, edge.revision);
        stream.update([1920, 1080], None, None);
        tracker.bind(OUTPUT, &stream, || panic!("hidden cursor"));
        assert!(tracker.handle.is_none());
    }

    #[test]
    fn older_duplication_moves_cannot_rewind_but_visibility_and_shape_win() {
        let stream = visible();
        let mut tracker = Tracker::default();
        tracker.bind(OUTPUT, &stream, || Some(sample(1, 5)));
        tracker.observe(OUTPUT, &stream, sample(34, 10));
        let current = stream.snapshot();
        let other = Some([4, 5]);
        for stamp in [9, 10] {
            assert_eq!(
                tracker.reconcile(&current, other, None, stamp),
                Some([33, 0])
            );
        }
        let mut description = current.shape.as_ref().unwrap().description;
        assert_eq!(
            tracker.reconcile(&current, other, Some(description), 9),
            current.position
        );
        tracker.bind(OUTPUT, &stream, || {
            panic!("animation must preserve the binding")
        });
        assert_eq!(tracker.reconcile(&current, other, None, 11), other);
        description.hotspot = [0, 0];
        assert_eq!(
            tracker.reconcile(&current, other, Some(description), 9),
            other
        );
        assert!(tracker.handle.is_none());
        tracker.bind(OUTPUT, &stream, || Some(sample(34, 12)));
        tracker.observe(OUTPUT, &stream, sample(40, 13));
        assert_eq!(tracker.reconcile(&stream.snapshot(), None, None, 12), None);
        assert!(tracker.handle.is_none());
    }

    #[test]
    fn hints_coalesce_retry_once_and_expire_with_the_mapping() {
        let stream = visible();
        let mut tracker = Tracker::default();
        let mapping = DesktopMapping::new(OUTPUT);
        tracker.bind(OUTPUT, &stream, || Some(sample(1, 5)));
        for _ in 0..2000 {
            mapping.pointer_moved();
        }
        tracker.pace(
            Instant::now() + Duration::from_millis(1),
            &mapping,
            OUTPUT,
            &stream,
            || panic!("no viewer"),
        );
        let _subscription = stream.subscribe(|| {});
        let mut reads = 0;
        let deadline = Instant::now() + Duration::from_millis(30);
        tracker.pace(deadline, &mapping, OUTPUT, &stream, || {
            reads += 1;
            Some(sample(if reads == 1 { 1 } else { 23 }, 6 + reads))
        });
        assert!(Instant::now() >= deadline);
        assert_eq!(reads, 2);
        assert_eq!(stream.snapshot().position, Some([22, 0]));
        mapping.pointer_moved();
        mapping.update(None);
        mapping.update(Some(OUTPUT));
        assert!(!mapping.wait_for_pointer_motion(Instant::now()));
        mapping.pointer_moved();
        tracker.pace(Instant::now(), &mapping, OUTPUT, &stream, || {
            panic!("video due")
        });
    }
}

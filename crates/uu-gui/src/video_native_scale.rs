//! Physical-pixel layout selection and publication identity for native SDR output.
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock,
};

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("ECLIPSE_EXPERIMENT_SDR_HALF_SCALE").as_deref() == Ok("1"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    Original,
    DirectNv12,
    Half,
}

pub(super) fn output(nv12: bool, source: [u32; 2], rect: [f32; 4]) -> Layout {
    static DIRECT: OnceLock<bool> = OnceLock::new();
    let direct = *DIRECT.get_or_init(|| std::env::var("ECLIPSE_NATIVE_NV12").as_deref() != Ok("0"));
    choose(enabled(), direct, nv12, source, rect)
}

fn choose(half: bool, direct: bool, nv12: bool, source: [u32; 2], rect: [f32; 4]) -> Layout {
    // Keep a single alternate surface per input generation. The explicit
    // half-size experiment retains its original full-resolution comparison.
    if select(half, nv12, source, rect) {
        Layout::Half
    } else if !half
        && direct
        && nv12
        && source.iter().all(|n| *n > 0 && n % 2 == 0)
        && rect.iter().all(|v| v.is_finite() && v.fract() == 0.)
        && rect[2] == source[0] as f32
        && rect[3] == source[1] as f32
    {
        Layout::DirectNv12
    } else {
        Layout::Original
    }
}

/// Rect is the actual native compositor's physical-pixel video rectangle,
/// including its origin. Fractional origins change the original filter phase.
pub(super) fn select(enabled: bool, nv12: bool, source: [u32; 2], rect: [f32; 4]) -> bool {
    enabled
        && nv12
        && rect.iter().all(|v| v.is_finite() && v.fract() == 0.)
        && rect[2] > 0.
        && rect[3] > 0.
        && source[0] as f64 == 2. * f64::from(rect[2])
        && source[1] as f64 == 2. * f64::from(rect[3])
}

/// A cached GPU resource is not a reusable publication identity. Each return
/// to that output retires late offers and publishes a new id/valid token.
pub(super) struct ImageOwner {
    pub id: u64,
    pub valid: Arc<AtomicBool>,
}
impl ImageOwner {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            valid: Arc::new(AtomicBool::new(true)),
        }
    }
    pub fn invalidate(&self) {
        self.valid.store(false, Ordering::Release);
    }
    pub fn renew(&mut self) {
        self.invalidate();
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn planar_composition_only_uses_exact_visible_sample_centers() {
        let size = [3840, 2160];
        let rect = [-10., 20., 3840., 2160.];
        assert_eq!(choose(false, true, true, size, rect), Layout::DirectNv12);
        assert_eq!(choose(false, false, true, size, rect), Layout::Original);
        assert_eq!(choose(false, true, false, size, rect), Layout::Original);
        assert_eq!(choose(true, true, true, size, rect), Layout::Original);
        assert_eq!(
            choose(true, true, true, size, [0., 0., 1920., 1080.]),
            Layout::Half
        );
        for rect in [
            [0., 0., 1920., 1080.],
            [-0.5, 0., 3840., 2160.],
            [0., 0., 3840., 2159.],
            [f32::NAN, 0., 3840., 2160.],
        ] {
            assert_eq!(choose(false, true, true, size, rect), Layout::Original);
        }
        assert_eq!(
            choose(false, true, true, [17, 10], [0., 0., 17., 10.]),
            Layout::Original
        );
    }

    #[test]
    fn exact_physical_ratio_requires_opt_in_nv12_and_aligned_origin() {
        let source = [3840, 2160];
        let rect = [0., 60., 1920., 1080.];
        assert!(select(true, true, source, rect));
        assert!(select(true, true, source, [-20., 60., 1920., 1080.]));
        assert!(!select(false, true, source, rect));
        assert!(!select(true, false, source, rect));
        for rect in [
            [0.5, 60., 1920., 1080.],
            [0., 60., 1921., 1080.],
            [0., 60., 1920., 1079.5],
            [0., 60., 0., 0.],
            [f32::NAN, 60., 1920., 1080.],
            [0., f32::INFINITY, 1920., 1080.],
        ] {
            assert!(!select(true, true, source, rect));
        }
    }
    #[test]
    fn returning_to_cached_output_cannot_reuse_an_old_offer() {
        let mut resource = ImageOwner::new();
        let first = (resource.id, resource.valid.clone());
        resource.invalidate();
        assert!(!first.1.load(Ordering::Acquire));
        resource.renew();
        let second = (resource.id, resource.valid.clone());
        assert_ne!(first.0, second.0);
        assert!(!first.1.load(Ordering::Acquire));
        assert!(second.1.load(Ordering::Acquire));
        resource.renew();
        assert!(!second.1.load(Ordering::Acquire));
        assert_ne!(second.0, resource.id);
    }
}

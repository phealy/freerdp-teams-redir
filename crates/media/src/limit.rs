//! The size and frame-rate cap `applyConstraints` puts on a camera track.
//!
//! In a meeting Teams asks for far less than the camera gives (416x234 at 15 fps, say, next to a
//! bit-rate cap on the sender); a track that ignores it sends 720p at 30 fps, several times what
//! the meeting server budgeted, and the others see a frozen picture.

use std::time::{Duration, Instant};

use crate::VideoConstraints;

#[derive(Debug, Default)]
pub(crate) struct FrameLimit {
    max: VideoConstraints,
    /// When the next frame is due, under a frame-rate cap.
    next_due: Option<Instant>,
}

impl FrameLimit {
    pub(crate) fn set(&mut self, max: VideoConstraints) {
        self.max = max;
        self.next_due = None;
    }

    /// Whether a `width` x `height` frame arriving `now` is passed on, and if so the size to send
    /// it at.
    pub(crate) fn admit(&mut self, now: Instant, width: u32, height: u32) -> Option<(u32, u32)> {
        if let Some(fps) = self.max.frame_rate.filter(|f| *f > 0.0) {
            let interval = Duration::from_secs_f64(1.0 / fps);
            // Frames come at the camera's pace, a little early or late; a quarter of an interval
            // of slack keeps 30 fps from turning into 10 when 15 is asked for.
            if let Some(due) = self.next_due
                && now + interval / 4 < due
            {
                return None;
            }
            let base = match self.next_due {
                Some(due) if now < due + interval => due,
                _ => now,
            };
            self.next_due = Some(base + interval);
        }
        Some(fit_within(width, height, self.max.width, self.max.height))
    }
}

/// `width` x `height` scaled down, keeping its shape, to fit `max_width` x `max_height`; never
/// scaled up. Sides are even, as I420 wants.
pub(crate) fn fit_within(
    width: u32,
    height: u32,
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> (u32, u32) {
    let mut scale = 1.0f64;
    if let Some(m) = max_width.filter(|m| *m > 0) {
        scale = scale.min(f64::from(m) / f64::from(width));
    }
    if let Some(m) = max_height.filter(|m| *m > 0) {
        scale = scale.min(f64::from(m) / f64::from(height));
    }
    if scale >= 1.0 {
        return (width, height);
    }
    let side = |n: u32| (((f64::from(n) * scale).round() as u32) & !1).max(2);
    (side(width), side(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(w: Option<u32>, h: Option<u32>, fps: Option<f64>) -> FrameLimit {
        let mut l = FrameLimit::default();
        l.set(VideoConstraints {
            width: w,
            height: h,
            frame_rate: fps,
        });
        l
    }

    #[test]
    fn pictures_shrink_to_fit_and_keep_their_shape() {
        assert_eq!(fit_within(1280, 720, Some(416), Some(234)), (416, 234));
        assert_eq!(fit_within(1280, 720, Some(320), Some(320)), (320, 180));
        assert_eq!(fit_within(1280, 720, None, Some(360)), (640, 360));
        assert_eq!(fit_within(640, 480, Some(1280), Some(720)), (640, 480));
        assert_eq!(fit_within(1280, 720, None, None), (1280, 720));
    }

    #[test]
    fn a_frame_rate_cap_keeps_every_other_frame_of_a_30_fps_camera_at_15() {
        let mut l = limit(Some(416), Some(234), Some(15.0));
        let t0 = Instant::now();
        let mut kept = 0;
        for i in 0..300u64 {
            // 30 fps with a millisecond of jitter either way.
            let jitter = if i % 2 == 0 { 1 } else { 0 };
            let at = t0 + Duration::from_micros(i * 33_333 + jitter * 1000);
            if let Some(size) = l.admit(at, 1280, 720) {
                assert_eq!(size, (416, 234));
                kept += 1;
            }
        }
        assert!((148..=152).contains(&kept), "{kept} of 300");
    }

    #[test]
    fn no_cap_passes_everything_and_a_new_cap_starts_at_once() {
        let mut l = FrameLimit::default();
        let t0 = Instant::now();
        assert_eq!(l.admit(t0, 1280, 720), Some((1280, 720)));
        assert_eq!(l.admit(t0, 1280, 720), Some((1280, 720)));
        l.set(VideoConstraints {
            frame_rate: Some(1.0),
            ..Default::default()
        });
        assert!(l.admit(t0, 1280, 720).is_some());
        assert!(l.admit(t0 + Duration::from_millis(500), 1280, 720).is_none());
        // A camera that stalls does not get a burst afterwards.
        assert!(l.admit(t0 + Duration::from_secs(5), 1280, 720).is_some());
        assert!(l.admit(t0 + Duration::from_millis(5100), 1280, 720).is_none());
    }
}

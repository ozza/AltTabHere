//! Where a window lands when it is moved to another monitor.

use windows::Win32::Foundation::RECT;

fn size(r: RECT) -> (i32, i32) {
    (r.right - r.left, r.bottom - r.top)
}

/// Moves `window` from the work area `from` to the work area `to`. The position keeps its place
/// relative to the work area, the size stays unless it does not fit, and the result is inside `to`.
pub fn moved_rect(window: RECT, from: RECT, to: RECT) -> RECT {
    let ((fw, fh), (tw, th), (w, h)) = (size(from), size(to), size(window));
    let (w, h) = (w.min(tw), h.min(th));
    let scale = |offset: i32, a: i32, b: i32| {
        if a > 0 { (offset as i64 * b as i64 / a as i64) as i32 } else { 0 }
    };
    let left = (to.left + scale(window.left - from.left, fw, tw)).clamp(to.left, to.right - w);
    let top = (to.top + scale(window.top - from.top, fh, th)).clamp(to.top, to.bottom - h);
    RECT { left, top, right: left + w, bottom: top + h }
}

/// A full screen window: it covers its whole monitor.
pub fn covers(window: RECT, monitor: RECT) -> bool {
    window.left <= monitor.left
        && window.top <= monitor.top
        && window.right >= monitor.right
        && window.bottom >= monitor.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    fn inside(a: RECT, b: RECT) -> bool {
        a.left >= b.left && a.top >= b.top && a.right <= b.right && a.bottom <= b.bottom
    }

    #[test]
    fn keeps_relative_position() {
        let (from, to) = (r(0, 0, 2560, 1400), r(2560, 0, 4480, 1040));
        let moved = moved_rect(r(100, 100, 900, 700), from, to);
        // The offset is scaled with the work area, the size is kept.
        assert_eq!(moved, r(2635, 74, 3435, 674));
    }

    #[test]
    fn shrinks_to_fit_smaller_monitor() {
        let (from, to) = (r(0, 0, 2560, 1400), r(2560, 0, 4480, 1040));
        assert_eq!(moved_rect(from, from, to), to);
    }

    #[test]
    fn stays_inside_when_near_edge() {
        let (from, to) = (r(0, 0, 2560, 1400), r(2560, 0, 4480, 1040));
        let moved = moved_rect(r(2000, 900, 2560, 1400), from, to);
        assert!(inside(moved, to));
        assert_eq!((moved.right - moved.left, moved.bottom - moved.top), (560, 500));
    }

    #[test]
    fn covers_full_monitor() {
        let monitor = r(0, 0, 1920, 1080);
        assert!(covers(monitor, monitor));
        assert!(!covers(r(0, 0, 1919, 1080), monitor));
    }
}

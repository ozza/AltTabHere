//! Where a window lands when it is moved to another monitor.

use windows::Win32::Foundation::RECT;

fn size(r: RECT) -> (i32, i32) {
    (r.right - r.left, r.bottom - r.top)
}

/// Moves `window` from the work area `from` to the work area `to`. The size stays unless it does
/// not fit. The free space on each side is scaled, so a window that was centered or docked to an
/// edge stays so, and the result is inside `to`.
pub fn moved_rect(window: RECT, from: RECT, to: RECT) -> RECT {
    let ((fw, fh), (tw, th), (w, h)) = (size(from), size(to), size(window));
    let (w, h) = (w.min(tw), h.min(th));
    let scale = |offset: i32, free_from: i32, free_to: i32| {
        if free_from > 0 { (offset as i64 * free_to as i64 / free_from as i64) as i32 } else { 0 }
    };
    let left = to.left + scale(window.left - from.left, fw - w, tw - w);
    let top = to.top + scale(window.top - from.top, fh - h, th - h);
    let (left, top) = (left.clamp(to.left, to.right - w), top.clamp(to.top, to.bottom - h));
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
        // The free space on each side is scaled, the size is kept.
        assert_eq!(moved, r(2623, 55, 3423, 655));
    }

    #[test]
    fn centered_window_stays_centered() {
        let (from, to) = (r(0, 0, 2560, 1400), r(2560, 0, 4480, 1040));
        assert_eq!(moved_rect(r(880, 400, 1680, 1000), from, to), r(3120, 220, 3920, 820));
    }

    #[test]
    fn docked_window_stays_docked() {
        let (from, to) = (r(2560, 0, 4480, 1040), r(0, 0, 2560, 1400));
        // Snapped to the right half: it stays against the right edge.
        assert_eq!(moved_rect(r(3520, 0, 4480, 1040), from, to), r(1600, 0, 2560, 1040));
    }

    #[test]
    fn empty_work_area_does_not_panic() {
        let moved = moved_rect(r(10, 10, 110, 110), r(0, 0, 0, 0), r(0, 0, 1920, 1040));
        assert_eq!(moved, r(0, 0, 100, 100));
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
        assert!(!covers(r(0, 1, 1920, 1080), monitor));
        assert!(!covers(r(0, 0, 1920, 1079), monitor));
    }
}

//! Where the popup goes relative to the tray icon. Port of `positionPopup` in `src/main/index.ts`.

/// A rectangle in physical screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// Top-left corner for a popup of `width` × `height`.
///
/// The popup's right edge lines up with the tray icon's right edge and is kept inside the work
/// area. It sits above the icon when it fits there (taskbar at the bottom), otherwise below it.
pub fn popup_position(tray: Rect, work_area: Rect, width: i32, height: i32) -> (i32, i32) {
    let rightmost = work_area.x + work_area.width - width;
    let x = (tray.x + tray.width - width).min(rightmost).max(work_area.x);
    let above = tray.y - height;
    let y = if above >= work_area.y {
        above
    } else {
        (tray.y + tray.height).min(work_area.y + work_area.height - height)
    };
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: i32 = 420;
    const H: i32 = 640;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn sits_above_a_bottom_taskbar_icon_with_right_edges_aligned() {
        let work = rect(0, 0, 1920, 1032);
        let tray = rect(1700, 1040, 24, 24);
        assert_eq!(popup_position(tray, work, W, H), (1700 + 24 - W, 1040 - H));
    }

    #[test]
    fn stays_inside_the_right_edge_of_the_work_area() {
        let work = rect(0, 0, 1920, 1032);
        let tray = rect(1910, 1040, 24, 24);
        assert_eq!(popup_position(tray, work, W, H).0, 1920 - W);
    }

    #[test]
    fn stays_inside_the_left_edge_of_the_work_area() {
        let work = rect(0, 0, 1920, 1032);
        let tray = rect(100, 1040, 24, 24);
        assert_eq!(popup_position(tray, work, W, H).0, 0);
    }

    #[test]
    fn drops_below_a_top_taskbar_icon() {
        let work = rect(0, 48, 1920, 1032);
        let tray = rect(1700, 12, 24, 24);
        assert_eq!(popup_position(tray, work, W, H).1, 36);
    }

    #[test]
    fn never_leaves_the_bottom_of_a_short_work_area() {
        let work = rect(0, 0, 1280, 700);
        let tray = rect(1200, 300, 24, 24);
        assert_eq!(popup_position(tray, work, W, H).1, 700 - H);
    }

    #[test]
    fn uses_the_monitor_offset_on_a_second_display() {
        let work = rect(1920, 0, 2560, 1392);
        let tray = rect(4300, 1400, 24, 24);
        assert_eq!(popup_position(tray, work, W, H), (4324 - W, 1400 - H));
        assert!(work.contains(4000, 10));
        assert!(!work.contains(100, 10));
    }
}

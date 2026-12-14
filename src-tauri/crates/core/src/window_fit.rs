//! Height of the popup for its content. Port of `src/main/window-fit.ts`.

pub const POPUP_WIDTH: f64 = 420.0;
const BASE_HEIGHT: f64 = 640.0;
/// Space the window keeps around its content.
const CHROME: f64 = 36.0;
/// Space left between the window and the edges of the work area.
const MARGIN: f64 = 24.0;

/// Window height, in logical pixels, for `content_height` on a screen whose work area is
/// `work_area_height` tall: never below 640 (or what the screen allows), never taller than the
/// work area minus a margin.
pub fn fit_window_height(content_height: f64, work_area_height: f64) -> f64 {
    let available = (work_area_height.floor() - MARGIN).max(200.0);
    if !content_height.is_finite() {
        return BASE_HEIGHT.min(available);
    }
    (content_height.ceil() + CHROME).max(BASE_HEIGHT).min(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_for_ten_rooms_and_clamps_to_the_work_area() {
        assert_eq!(fit_window_height(660.0, 900.0), 696.0);
        assert_eq!(fit_window_height(1000.0, 768.0), 744.0);
    }

    #[test]
    fn handles_invalid_and_tiny_heights() {
        assert_eq!(fit_window_height(f64::NAN, 900.0), 640.0);
        assert_eq!(fit_window_height(f64::INFINITY, 900.0), 640.0);
        assert_eq!(fit_window_height(20.0, 900.0), 640.0);
        assert_eq!(fit_window_height(20.0, 500.0), 476.0);
        assert_eq!(fit_window_height(20.0, 100.0), 200.0);
    }
}

//! Keeps the overlay reachable: a saved position from a monitor that's no longer there
//! (e.g. a laptop that was last used docked to a bigger or second screen) would otherwise
//! reopen the window - undecorated, so without a title bar to grab - entirely off-screen.
//!
//! Works on the native window in physical pixels, the same space Windows reports
//! monitors in, so the check doesn't depend on per-monitor DPI scaling.

use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::{info, warn};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect},
    UI::WindowsAndMessaging::{
        GetSystemMetrics, GetWindowRect, IsIconic, SM_CMONITORS, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowPos,
    },
};

/// How much of the window (physical pixels, per axis) must overlap a monitor's work area
/// to count as reachable. Capped at the window's own size for very small windows.
const MIN_VISIBLE: [i32; 2] = [120, 60];

/// How often to look for a changed display setup (monitor plugged in/out, resolution or
/// arrangement changed).
const DISPLAY_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Watches the display setup and pulls the window back onto a screen at startup and
/// whenever the setup changes. It deliberately doesn't check otherwise, so the user can
/// still park the window partly off-screen on purpose.
pub struct OnScreenGuard {
    /// Display setup at the last check; `None` before the first one.
    last_layout: Option<[i32; 5]>,
    last_poll: Instant,
}

impl Default for OnScreenGuard {
    fn default() -> Self {
        Self {
            last_layout: None,
            last_poll: Instant::now(),
        }
    }
}

impl OnScreenGuard {
    /// Call every frame; cheap except on the first frame and when the displays changed.
    pub fn update(&mut self, window: &impl HasWindowHandle) {
        if self.last_layout.is_some() && self.last_poll.elapsed() < DISPLAY_POLL_INTERVAL {
            return;
        }
        self.last_poll = Instant::now();

        let layout = display_layout();
        if self.last_layout == Some(layout) {
            return;
        }
        let Some(hwnd) = hwnd(window) else {
            return;
        };
        // A minimized window sits at (-32000, -32000); it'll be checked again once the
        // layout next changes, and Windows restores it to its last on-screen spot anyway.
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return;
        }
        self.last_layout = Some(layout);
        bring_on_screen(hwnd);
    }
}

/// Monitor count and the bounding box of all monitors: changes whenever a monitor is
/// connected/disconnected or the arrangement/resolution changes.
fn display_layout() -> [i32; 5] {
    unsafe {
        [
            GetSystemMetrics(SM_CMONITORS),
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ]
    }
}

fn hwnd(window: &impl HasWindowHandle) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// Moves the window fully into the work area of the nearest monitor if too little of it
/// is on any monitor to grab it.
fn bring_on_screen(hwnd: HWND) {
    let mut window = RECT::default();
    if let Err(err) = unsafe { GetWindowRect(hwnd, &raw mut window) } {
        warn!("Couldn't read the window position: {err}");
        return;
    }
    // Picks the monitor with the largest overlap, or the closest one if none overlap
    let monitor = unsafe { MonitorFromRect(&raw const window, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap_or(0),
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        warn!("Couldn't read the monitor's work area");
        return;
    }
    let Some(target) = clamped_position(window, info.rcWork) else {
        return;
    };
    info!(
        "Window at ({}, {}) was off-screen; moving it to ({}, {})",
        window.left, window.top, target[0], target[1]
    );
    if let Err(err) = unsafe {
        SetWindowPos(
            hwnd,
            None,
            target[0],
            target[1],
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    } {
        warn!("Couldn't move the window back on screen: {err}");
    }
}

/// Where to move `window` so it lies within `work`, or `None` if enough of it is already
/// inside to grab. A window bigger than the work area is aligned to its top-left.
fn clamped_position(window: RECT, work: RECT) -> Option<[i32; 2]> {
    let size = [window.right - window.left, window.bottom - window.top];
    let overlap = [
        window.right.min(work.right) - window.left.max(work.left),
        window.bottom.min(work.bottom) - window.top.max(work.top),
    ];
    let reachable = (0..2).all(|i| overlap[i] >= MIN_VISIBLE[i].min(size[i]));
    if reachable {
        return None;
    }
    let clamp = |pos: i32, size: i32, min: i32, max: i32| pos.min(max - size).max(min);
    Some([
        clamp(window.left, size[0], work.left, work.right),
        clamp(window.top, size[1], work.top, work.bottom),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    const WORK: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    #[test]
    fn leaves_visible_window_alone() {
        assert_eq!(clamped_position(rect(100, 100, 780, 440), WORK), None);
        // Mostly off the right edge, but enough left to grab
        assert_eq!(clamped_position(rect(1700, 100, 2380, 440), WORK), None);
    }

    #[test]
    fn pulls_back_window_from_missing_monitor() {
        // Was on a second monitor to the right
        assert_eq!(
            clamped_position(rect(2500, 300, 3180, 640), WORK),
            Some([1240, 300])
        );
        // Was on a taller monitor, now below the bottom edge
        assert_eq!(
            clamped_position(rect(200, 1300, 880, 1640), WORK),
            Some([200, 700])
        );
        // Was on a monitor to the top-left
        assert_eq!(
            clamped_position(rect(-900, -500, -220, -160), WORK),
            Some([0, 0])
        );
    }

    #[test]
    fn pulls_back_barely_visible_window() {
        assert_eq!(
            clamped_position(rect(1900, 100, 2580, 440), WORK),
            Some([1240, 100])
        );
    }

    #[test]
    fn aligns_oversized_window_top_left() {
        let work = rect(-1280, 0, 0, 1000);
        assert_eq!(
            clamped_position(rect(500, 0, 2500, 1200), work),
            Some([-1280, 0])
        );
    }
}

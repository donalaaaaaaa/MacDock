//! Multi-monitor physical metrics and Per-Monitor DPI helpers.

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub id: HMONITOR,
    pub rect: RECT,
    pub scale: f32,
}

impl Display {
    fn from_monitor(id: HMONITOR) -> Self {
        unsafe {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let rect = if GetMonitorInfoW(id, &mut info).as_bool() {
                info.rcMonitor
            } else {
                RECT {
                    left: 0,
                    top: 0,
                    right: GetSystemMetrics(SM_CXSCREEN).max(1),
                    bottom: GetSystemMetrics(SM_CYSCREEN).max(1),
                }
            };
            let (mut dx, mut dy) = (96u32, 96u32);
            let scale = if GetDpiForMonitor(id, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
                (dx as f32 / 96.0).clamp(0.5, 6.0)
            } else {
                1.0
            };
            Self { id, rect, scale }
        }
    }

    pub fn primary() -> Self {
        let id = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        Self::from_monitor(id)
    }

    pub fn from_hwnd(hwnd: HWND) -> Self {
        let id = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        Self::from_monitor(id)
    }

    pub fn width_px(self) -> i32 {
        self.rect.right.saturating_sub(self.rect.left).max(1)
    }

    pub fn height_px(self) -> i32 {
        self.rect.bottom.saturating_sub(self.rect.top).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_monitor_coords_compute_positive_dimensions_without_overflow() {
        let d = Display {
            id: HMONITOR::default(),
            rect: RECT {
                left: -2560,
                top: -1440,
                right: 0,
                bottom: 0,
            },
            scale: 1.5,
        };
        assert_eq!(d.width_px(), 2560);
        assert_eq!(d.height_px(), 1440);

        // Extreme inverted/overflowing rect saturates cleanly without panicking
        let bad = Display {
            id: HMONITOR::default(),
            rect: RECT {
                left: i32::MIN,
                top: 100,
                right: i32::MAX,
                bottom: 50,
            },
            scale: 1.0,
        };
        assert_eq!(bad.width_px(), i32::MAX);
        assert_eq!(bad.height_px(), 1);
    }
}

//! Primary monitor physical metrics and DPI helpers.

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, HMONITOR, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    pub id: HMONITOR,
    pub rect: RECT,
    pub scale: f32,
}

impl Display {
    pub fn primary() -> Self {
        unsafe {
            let id = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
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
                    right: GetSystemMetrics(SM_CXSCREEN),
                    bottom: GetSystemMetrics(SM_CYSCREEN),
                }
            };
            let (mut dx, mut dy) = (96u32, 96u32);
            let scale = if GetDpiForMonitor(id, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
                dx as f32 / 96.0
            } else {
                1.0
            };
            Self { id, rect, scale }
        }
    }

    pub fn width_px(self) -> i32 {
        (self.rect.right - self.rect.left).max(1)
    }

    pub fn height_px(self) -> i32 {
        (self.rect.bottom - self.rect.top).max(1)
    }
}

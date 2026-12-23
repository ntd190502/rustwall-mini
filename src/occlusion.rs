use std::mem;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE,
    QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowRect, IsIconic, IsWindowVisible, IsZoomed,
};

const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
];

pub fn is_desktop_covered(our_hwnd: HWND) -> bool {
    unsafe {
        let mut state: i32 = 0;
        if SHQueryUserNotificationState(&mut state) == 0 {
            if state == QUNS_NOT_PRESENT
                || state == QUNS_BUSY
                || state == QUNS_RUNNING_D3D_FULL_SCREEN
                || state == QUNS_PRESENTATION_MODE
            {
                return true;
            }
        }

        let fg = GetForegroundWindow();
        if fg.is_null() || fg == our_hwnd || IsWindowVisible(fg) == 0 || IsIconic(fg) != 0 {
            return false;
        }

        let mut cls_buf = [0u16; 128];
        let len = GetClassNameW(fg, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        if len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..len as usize]);
            if SHELL_CLASSES.iter().any(|&c| c == cls) {
                return false;
            }
        }

        if IsZoomed(fg) != 0 {
            return true;
        }

        let mut win_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(fg, &mut win_rect) == 0 {
            return false;
        }

        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
        if monitor.is_null() {
            return false;
        }
        let mut mi = MONITORINFO {
            cbSize: mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        if GetMonitorInfoW(monitor, &mut mi) == 0 {
            return false;
        }

        let work = mi.rcWork;
        let work_area = ((work.right - work.left).max(1) as i64)
            * ((work.bottom - work.top).max(1) as i64);

        let inter_l = win_rect.left.max(work.left);
        let inter_t = win_rect.top.max(work.top);
        let inter_r = win_rect.right.min(work.right);
        let inter_b = win_rect.bottom.min(work.bottom);
        let inter_area =
            ((inter_r - inter_l).max(0) as i64) * ((inter_b - inter_t).max(0) as i64);

        inter_area * 100 >= work_area * 95
    }
}

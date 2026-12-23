use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    RedrawWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, FindWindowW, GetShellWindow, GetSystemMetrics, GetWindowLongW,
    GetWindowRect, SendMessageTimeoutW, SetLayeredWindowAttributes, SetParent, SetWindowLongW,
    SetWindowPos, GWL_EXSTYLE, GWL_STYLE, LWA_ALPHA, SMTO_NORMAL, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, WS_CAPTION, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_POPUP, WS_THICKFRAME, WS_VISIBLE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopMode {
    RaisedDesktop,
    ClassicWorkerW,
}

impl DesktopMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DesktopMode::RaisedDesktop => "RaisedDesktop (Win11 24H2/25H2)",
            DesktopMode::ClassicWorkerW => "ClassicWorkerW (Win10/Win11 <=23H2)",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VirtualRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub struct DesktopHost {
    pub mode: DesktopMode,
    pub progman: HWND,
    pub parent: HWND,
    pub shell_def_view: HWND,
    pub rect: VirtualRect,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn virtual_screen_rect() -> VirtualRect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        VirtualRect { x, y, w, h }
    }
}

fn find_progman() -> Option<HWND> {
    unsafe {
        let cls = to_wide_null("Progman");
        let h = FindWindowW(cls.as_ptr(), ptr::null());
        if !h.is_null() {
            return Some(h);
        }
        let sh = GetShellWindow();
        if !sh.is_null() {
            return Some(sh);
        }
        None
    }
}

fn trigger_progman(progman: HWND) {
    unsafe {
        let mut result: usize = 0;
        let ok = SendMessageTimeoutW(
            progman,
            0x052C,
            0x0000_000D,
            0x0000_0001,
            SMTO_NORMAL,
            1000,
            &mut result as *mut usize,
        );
        if ok == 0 {
            let mut result2: usize = 0;
            SendMessageTimeoutW(
                progman,
                0x052C,
                0 as WPARAM,
                0 as LPARAM,
                SMTO_NORMAL,
                1000,
                &mut result2 as *mut usize,
            );
        }
    }
}

struct EnumSearch {
    def_view: HWND,
    workerw: HWND,
}

unsafe extern "system" fn enum_find_workerw(hwnd: HWND, lparam: LPARAM) -> i32 {
    let state = &mut *(lparam as *mut EnumSearch);
    let def_cls = to_wide_null("SHELLDLL_DefView");
    let worker_cls = to_wide_null("WorkerW");
    let def_view = FindWindowExW(hwnd, ptr::null_mut(), def_cls.as_ptr(), ptr::null());
    if !def_view.is_null() {
        state.def_view = def_view;
        let sibling = FindWindowExW(ptr::null_mut(), hwnd, worker_cls.as_ptr(), ptr::null());
        if !sibling.is_null() {
            state.workerw = sibling;
        }
        return 0;
    }
    1
}

impl DesktopHost {
    pub fn discover() -> Result<Self, String> {
        let progman = find_progman().ok_or_else(|| "Progman / GetShellWindow not found".to_string())?;
        trigger_progman(progman);

        let rect = virtual_screen_rect();
        let def_cls = to_wide_null("SHELLDLL_DefView");

        unsafe {
            let ex_style = GetWindowLongW(progman, GWL_EXSTYLE) as u32;
            let def_view_under_progman =
                FindWindowExW(progman, ptr::null_mut(), def_cls.as_ptr(), ptr::null());

            if (ex_style & WS_EX_NOREDIRECTIONBITMAP) != 0 && !def_view_under_progman.is_null() {
                return Ok(Self {
                    mode: DesktopMode::RaisedDesktop,
                    progman,
                    parent: progman,
                    shell_def_view: def_view_under_progman,
                    rect,
                });
            }

            // Fallback: Classic WorkerW (Win10 / Win11 <=23H2)
            let mut search = EnumSearch {
                def_view: ptr::null_mut(),
                workerw: ptr::null_mut(),
            };
            EnumWindows(Some(enum_find_workerw), &mut search as *mut EnumSearch as LPARAM);

            if !search.workerw.is_null() {
                return Ok(Self {
                    mode: DesktopMode::ClassicWorkerW,
                    progman,
                    parent: search.workerw,
                    shell_def_view: search.def_view,
                    rect,
                });
            }

            // Second attempt: some builds keep SHELLDLL_DefView directly under Progman without WS_EX_NOREDIRECTIONBITMAP
            if !def_view_under_progman.is_null() {
                return Ok(Self {
                    mode: DesktopMode::RaisedDesktop,
                    progman,
                    parent: progman,
                    shell_def_view: def_view_under_progman,
                    rect,
                });
            }

            Err(format!(
                "Could not locate desktop layer (progman=0x{:X}, ex_style=0x{:08X})",
                progman as usize, ex_style
            ))
        }
    }

    pub fn attach(&mut self, wallpaper_hwnd: HWND) -> Result<(), String> {
        self.rect = virtual_screen_rect();
        unsafe {
            let mut style = GetWindowLongW(wallpaper_hwnd, GWL_STYLE) as u32;
            style &= !(WS_POPUP | WS_CAPTION | WS_THICKFRAME);
            style |= WS_CHILD | WS_VISIBLE;
            SetWindowLongW(wallpaper_hwnd, GWL_STYLE, style as i32);

            let mut ex_style = GetWindowLongW(wallpaper_hwnd, GWL_EXSTYLE) as u32;
            ex_style |= WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            if self.mode == DesktopMode::RaisedDesktop {
                ex_style |= WS_EX_LAYERED;
            }
            SetWindowLongW(wallpaper_hwnd, GWL_EXSTYLE, ex_style as i32);

            if self.mode == DesktopMode::RaisedDesktop {
                if SetLayeredWindowAttributes(wallpaper_hwnd, 0, 255, LWA_ALPHA) == 0 {
                    let err = GetLastError();
                    return Err(format!("SetLayeredWindowAttributes failed: err={err}"));
                }
            }

            let prev_parent = SetParent(wallpaper_hwnd, self.parent);
            if prev_parent.is_null() {
                let err = GetLastError();
                if err != 0 {
                    return Err(format!(
                        "SetParent(0x{:X}, 0x{:X}) failed: err={err}",
                        wallpaper_hwnd as usize, self.parent as usize
                    ));
                }
            }

            let mut parent_rect = RECT {
                left: 0,
                top: 0,
                right: self.rect.w,
                bottom: self.rect.h,
            };
            GetWindowRect(self.parent, &mut parent_rect);
            let local_x = self.rect.x - parent_rect.left;
            let local_y = self.rect.y - parent_rect.top;

            let insert_after = if self.mode == DesktopMode::RaisedDesktop
                && !self.shell_def_view.is_null()
            {
                self.shell_def_view
            } else {
                ptr::null_mut()
            };

            let ok = SetWindowPos(
                wallpaper_hwnd,
                insert_after,
                local_x,
                local_y,
                self.rect.w,
                self.rect.h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
            );
            if ok == 0 {
                let err = GetLastError();
                return Err(format!("SetWindowPos failed: err={err}"));
            }

            Ok(())
        }
    }

    pub fn restore(&self) {
        restore_desktop(self.progman, self.parent);
    }
}

pub fn restore_desktop(progman: HWND, parent: HWND) {
    unsafe {
        if !parent.is_null() {
            RedrawWindow(
                parent,
                ptr::null(),
                ptr::null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
        if !progman.is_null() && progman != parent {
            RedrawWindow(
                progman,
                ptr::null(),
                ptr::null_mut(),
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
    }
}

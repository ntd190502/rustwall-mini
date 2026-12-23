use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    RedrawWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, EnumWindows, FindWindowExW, FindWindowW, GetParent, GetShellWindow,
    GetSystemMetrics, GetWindowLongW, GetWindowRect, SendMessageTimeoutW,
    SetLayeredWindowAttributes, SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_BOTTOM, LWA_ALPHA,
    SMTO_NORMAL, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WS_CHILD, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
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
        let progman =
            find_progman().ok_or_else(|| "Progman / GetShellWindow not found".to_string())?;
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

            let mut search = EnumSearch {
                def_view: ptr::null_mut(),
                workerw: ptr::null_mut(),
            };
            EnumWindows(
                Some(enum_find_workerw),
                &mut search as *mut EnumSearch as LPARAM,
            );

            if !search.workerw.is_null() {
                return Ok(Self {
                    mode: DesktopMode::ClassicWorkerW,
                    progman,
                    parent: search.workerw,
                    shell_def_view: search.def_view,
                    rect,
                });
            }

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

    fn local_coords(&self) -> (i32, i32) {
        let mut parent_rect = RECT {
            left: 0,
            top: 0,
            right: self.rect.w,
            bottom: self.rect.h,
        };
        unsafe {
            GetWindowRect(self.parent, &mut parent_rect);
        }
        (self.rect.x - parent_rect.left, self.rect.y - parent_rect.top)
    }

    /// Creates the wallpaper window directly as a `WS_CHILD` of `Progman` (Win11 24H2/25H2
    /// Raised Desktop) or `WorkerW` (classic), with `WS_EX_LAYERED | WS_EX_TRANSPARENT |
    /// WS_EX_NOACTIVATE` so DirectComposition visuals composite cleanly behind desktop icons.
    pub fn create_wallpaper_window(
        &mut self,
        hinst: *mut c_void,
        class_name: &str,
    ) -> Result<HWND, String> {
        self.rect = virtual_screen_rect();
        let (local_x, local_y) = self.local_coords();
        let cls = to_wide_null(class_name);
        let title = to_wide_null("RustWallMini");

        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                cls.as_ptr(),
                title.as_ptr(),
                WS_CHILD,
                local_x,
                local_y,
                self.rect.w,
                self.rect.h,
                self.parent,
                ptr::null_mut(),
                hinst,
                ptr::null(),
            );
            if hwnd.is_null() {
                let err = GetLastError();
                return Err(format!(
                    "CreateWindowExW(wallpaper child) failed: err={err} parent=0x{:X} rect=({},{},{},{})",
                    self.parent as usize, local_x, local_y, self.rect.w, self.rect.h
                ));
            }

            if SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) == 0 {
                let err = GetLastError();
                return Err(format!("SetLayeredWindowAttributes failed: err={err}"));
            }

            let insert_after = if self.mode == DesktopMode::RaisedDesktop
                && !self.shell_def_view.is_null()
            {
                self.shell_def_view
            } else {
                HWND_BOTTOM
            };

            let ok = SetWindowPos(
                hwnd,
                insert_after,
                local_x,
                local_y,
                self.rect.w,
                self.rect.h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            if ok == 0 {
                let err = GetLastError();
                return Err(format!("SetWindowPos failed: err={err}"));
            }

            ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            let actual_parent = GetParent(hwnd);
            if actual_parent != self.parent {
                return Err(format!(
                    "Unexpected parent after create: got=0x{:X}, expected=0x{:X}",
                    actual_parent as usize, self.parent as usize
                ));
            }

            Ok(hwnd)
        }
    }

    pub fn reposition(&mut self, hwnd: HWND) -> Result<(), String> {
        self.rect = virtual_screen_rect();
        let (local_x, local_y) = self.local_coords();
        let insert_after = if self.mode == DesktopMode::RaisedDesktop
            && !self.shell_def_view.is_null()
        {
            self.shell_def_view
        } else {
            HWND_BOTTOM
        };
        unsafe {
            let ok = SetWindowPos(
                hwnd,
                insert_after,
                local_x,
                local_y,
                self.rect.w,
                self.rect.h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            if ok == 0 {
                let err = GetLastError();
                return Err(format!("SetWindowPos(reposition) failed: err={err}"));
            }
        }
        Ok(())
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

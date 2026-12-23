use std::mem;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    LoadIconW, SetForegroundWindow, TrackPopupMenu, HICON, ICONINFO, IDI_APPLICATION, MF_CHECKED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, WM_APP,
};

use crate::config::{is_autostart_enabled, Config, ScaleMode};

pub const WM_TRAY_ICON: u32 = WM_APP + 1;
const TRAY_UID: u32 = 1;

pub const CMD_OPEN_FILE: usize = 1001;
pub const CMD_PAUSE_TOGGLE: usize = 1002;
pub const CMD_FPS_ORIG: usize = 1010;
pub const CMD_FPS_15: usize = 1011;
pub const CMD_FPS_10: usize = 1012;
pub const CMD_FPS_5: usize = 1013;
pub const CMD_SCALE_FILL: usize = 1020;
pub const CMD_SCALE_FIT: usize = 1021;
pub const CMD_PAUSE_COVER: usize = 1030;
pub const CMD_AUTOSTART: usize = 1031;
pub const CMD_EXIT: usize = 1099;

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct TrayIcon {
    hwnd: HWND,
    hicon: HICON,
    owns_icon: bool,
    added: bool,
}

impl TrayIcon {
    pub fn add(hwnd: HWND) -> Self {
        let (hicon, owns_icon) = create_mini_icon();
        let mut nid: NOTIFYICONDATAW = unsafe { mem::zeroed() };
        nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = hicon;

        let tip = "rustwall-mini";
        for (i, ch) in tip.encode_utf16().enumerate() {
            if i + 1 >= nid.szTip.len() {
                break;
            }
            nid.szTip[i] = ch;
        }

        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 };
        Self {
            hwnd,
            hicon,
            owns_icon,
            added,
        }
    }

    pub fn remove(&mut self) {
        if self.added {
            unsafe {
                let mut nid: NOTIFYICONDATAW = mem::zeroed();
                nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
                nid.hWnd = self.hwnd;
                nid.uID = TRAY_UID;
                Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.added = false;
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        self.remove();
        if self.owns_icon && !self.hicon.is_null() {
            unsafe {
                DestroyIcon(self.hicon);
            }
        }
    }
}

fn create_mini_icon() -> (HICON, bool) {
    unsafe {
        // 16x16 simple teal/slate rounded icon (BGRA)
        let mut color = [0u8; 16 * 16 * 4];
        for y in 0..16usize {
            for x in 0..16usize {
                let idx = (y * 16 + x) * 4;
                let border = x == 0 || x == 15 || y == 0 || y == 15;
                let inner_frame = (x == 2 || x == 13 || y == 2 || y == 13) && (2..=13).contains(&x) && (2..=13).contains(&y);
                let play = x >= 6 && x <= 10 && y >= 5 && y <= 10 && (y - 5) >= (x - 6) / 2 && (10 - y) >= (x - 6) / 2;
                if border {
                    color[idx] = 0;
                    color[idx + 1] = 0;
                    color[idx + 2] = 0;
                    color[idx + 3] = 0;
                } else if play {
                    color[idx] = 240;
                    color[idx + 1] = 245;
                    color[idx + 2] = 250;
                    color[idx + 3] = 255;
                } else if inner_frame {
                    color[idx] = 212;
                    color[idx + 1] = 182;
                    color[idx + 2] = 6;
                    color[idx + 3] = 255;
                } else {
                    color[idx] = 42;
                    color[idx + 1] = 32;
                    color[idx + 2] = 20;
                    color[idx + 3] = 255;
                }
            }
        }
        let mask = [0u8; 16 * 2];
        let hbm_color = CreateBitmap(16, 16, 1, 32, color.as_ptr() as *const _);
        let hbm_mask = CreateBitmap(16, 16, 1, 1, mask.as_ptr() as *const _);
        if hbm_color.is_null() || hbm_mask.is_null() {
            if !hbm_color.is_null() {
                DeleteObject(hbm_color as HGDIOBJ);
            }
            if !hbm_mask.is_null() {
                DeleteObject(hbm_mask as HGDIOBJ);
            }
            return (LoadIconW(ptr::null_mut(), IDI_APPLICATION), false);
        }
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&info);
        DeleteObject(hbm_color as HGDIOBJ);
        DeleteObject(hbm_mask as HGDIOBJ);
        if icon.is_null() {
            (LoadIconW(ptr::null_mut(), IDI_APPLICATION), false)
        } else {
            (icon, true)
        }
    }
}

pub fn show_context_menu(hwnd: HWND, cfg: &Config, paused: bool) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }

        let open_txt = to_wide_null("Chon anh dong...");
        AppendMenuW(menu, MF_STRING, CMD_OPEN_FILE, open_txt.as_ptr());

        let pause_txt = to_wide_null("Tam dung");
        let pause_flag = if paused { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, MF_STRING | pause_flag, CMD_PAUSE_TOGGLE, pause_txt.as_ptr());

        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());

        let fps_menu = CreatePopupMenu();
        for (cmd, label, fps) in [
            (CMD_FPS_ORIG, "Goc (Original)", 0u32),
            (CMD_FPS_15, "15 FPS", 15),
            (CMD_FPS_10, "10 FPS", 10),
            (CMD_FPS_5, "5 FPS", 5),
        ] {
            let txt = to_wide_null(label);
            let fl = if cfg.max_fps == fps { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(fps_menu, MF_STRING | fl, cmd, txt.as_ptr());
        }
        let fps_title = to_wide_null("Gioi han FPS");
        AppendMenuW(menu, MF_POPUP, fps_menu as usize, fps_title.as_ptr());

        let scale_menu = CreatePopupMenu();
        let fill_txt = to_wide_null("Lap day (Fill)");
        let fit_txt = to_wide_null("Vua khung (Fit)");
        AppendMenuW(
            scale_menu,
            MF_STRING | if cfg.scale == ScaleMode::Fill { MF_CHECKED } else { MF_UNCHECKED },
            CMD_SCALE_FILL,
            fill_txt.as_ptr(),
        );
        AppendMenuW(
            scale_menu,
            MF_STRING | if cfg.scale == ScaleMode::Fit { MF_CHECKED } else { MF_UNCHECKED },
            CMD_SCALE_FIT,
            fit_txt.as_ptr(),
        );
        let scale_title = to_wide_null("Ti le anh");
        AppendMenuW(menu, MF_POPUP, scale_menu as usize, scale_title.as_ptr());

        let cover_txt = to_wide_null("Tu pause khi bi che");
        let cover_fl = if cfg.pause_on_cover { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, MF_STRING | cover_fl, CMD_PAUSE_COVER, cover_txt.as_ptr());

        let auto_txt = to_wide_null("Khoi dong cung Windows");
        let auto_fl = if is_autostart_enabled() { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, MF_STRING | auto_fl, CMD_AUTOSTART, auto_txt.as_ptr());

        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());

        let exit_txt = to_wide_null("Thoat");
        AppendMenuW(menu, MF_STRING, CMD_EXIT, exit_txt.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(menu);
    }
}

pub fn pick_image_file(owner: HWND) -> Option<PathBuf> {
    let filter: Vec<u16> = "Animated & Video (*.gif;*.webp;*.mp4;*.png;*.jpg)\0*.gif;*.webp;*.mp4;*.m4v;*.mov;*.png;*.jpg;*.jpeg\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let mut file_buf = vec![0u16; 1024];

    let mut ofn: OPENFILENAMEW = unsafe { mem::zeroed() };
    ofn.lStructSize = mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path_str = String::from_utf16_lossy(&file_buf[..end]);
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

/// Runs the native Win32 file picker inside a short-lived helper subprocess so the 120+
/// Explorer/Shell Extension DLLs loaded by `GetOpenFileNameW` are released immediately.
pub fn pick_image_file_out_of_process() -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = std::env::current_exe().ok()?;
    let output = std::process::Command::new(exe)
        .arg("--pick-file")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

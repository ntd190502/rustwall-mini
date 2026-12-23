#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod decoder;
mod desktop;
mod occlusion;
mod render;
mod tray;
mod video;

use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    PostQuitMessage, RegisterClassExW, SetTimer, TranslateMessage, CW_USEDEFAULT, HTTRANSPARENT,
    MA_NOACTIVATE, MSG, WM_COMMAND, WM_DESTROY, WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_MOUSEACTIVATE,
    WM_NCHITTEST, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW, WS_EX_TOOLWINDOW,
    WS_OVERLAPPEDWINDOW,
};

use config::{app_data_dir, log_path, set_autostart, Config, ScaleMode};
use decoder::WallpaperMedia;
use desktop::DesktopHost;
use occlusion::is_desktop_covered;
use render::D3dPresenter;
use tray::{
    pick_image_file, pick_image_file_out_of_process, show_context_menu, TrayIcon, CMD_AUTOSTART,
    CMD_EXIT, CMD_FPS_10, CMD_FPS_15, CMD_FPS_5, CMD_FPS_ORIG, CMD_OPEN_FILE, CMD_PAUSE_COVER,
    CMD_PAUSE_TOGGLE, CMD_SCALE_FILL, CMD_SCALE_FIT, WM_TRAY_ICON,
};

const TIMER_FRAME: usize = 1;
const TIMER_SELF_TEST: usize = 2;
const COVERED_POLL_MS: u32 = 500;
const MUTEX_NAME: &str = "Local\\RustWallMiniMutex";
const WALLPAPER_CLASS: &str = "RustWallMiniSurface";
const CONTROLLER_CLASS: &str = "RustWallMiniController";

struct Logger {
    file: Option<std::fs::File>,
    stdout: bool,
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

fn init_logger(stdout: bool) {
    let _ = fs::create_dir_all(app_data_dir());
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path())
        .ok();
    let _ = LOGGER.set(Mutex::new(Logger { file, stdout }));
}

fn log_line(msg: &str) {
    if let Some(lock) = LOGGER.get() {
        if let Ok(mut logger) = lock.lock() {
            let line = format!("{msg}\n");
            if let Some(f) = logger.file.as_mut() {
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
            if logger.stdout {
                let _ = std::io::stdout().write_all(line.as_bytes());
            }
        }
    }
}

struct CliArgs {
    image_path: Option<PathBuf>,
    max_fps: Option<u32>,
    scale: Option<ScaleMode>,
    no_pause_on_cover: bool,
    no_tray: bool,
    log_stdout: bool,
    self_test_secs: Option<u64>,
}

fn parse_args() -> CliArgs {
    let mut out = CliArgs {
        image_path: None,
        max_fps: None,
        scale: None,
        no_pause_on_cover: false,
        no_tray: false,
        log_stdout: false,
        self_test_secs: None,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--max-fps" => {
                if let Some(v) = args.get(i + 1) {
                    if let Ok(n) = v.parse::<u32>() {
                        out.max_fps = Some(n);
                    }
                    i += 1;
                }
            }
            "--scale" => {
                if let Some(v) = args.get(i + 1) {
                    out.scale = ScaleMode::from_str(v);
                    i += 1;
                }
            }
            "--no-pause-on-cover" => out.no_pause_on_cover = true,
            "--no-tray" => out.no_tray = true,
            "--log-stdout" => out.log_stdout = true,
            "--self-test-secs" => {
                if let Some(v) = args.get(i + 1) {
                    if let Ok(s) = v.parse::<u64>() {
                        out.self_test_secs = Some(s.max(1));
                    }
                    i += 1;
                }
            }
            other if !other.starts_with('-') => {
                out.image_path = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }
    out
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct AppState {
    config: Config,
    persist_config: bool,
    desktop: DesktopHost,
    wallpaper_hwnd: HWND,
    controller_hwnd: HWND,
    presenter: D3dPresenter,
    media: Option<WallpaperMedia>,
    paused: bool,
    covered: bool,
    frames_rendered: u64,
    covered_ticks: u64,
    started_at: Instant,
}

thread_local! {
    static APP_STATE: RefCell<Option<Box<AppState>>> = const { RefCell::new(None) };
}

fn with_app<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut AppState) -> R,
{
    APP_STATE.with(|cell| {
        // Use try_borrow_mut so re-entrant Win32 messages pumped by COM / Media Foundation
        // never trigger a RefCell BorrowMutError panic.
        let mut guard = cell.try_borrow_mut().ok()?;
        let state = guard.as_mut()?;
        Some(f(state))
    })
}

impl AppState {
    fn schedule_frame(&self, delay_ms: u32) {
        unsafe {
            SetTimer(self.controller_hwnd, TIMER_FRAME, delay_ms.max(16), None);
        }
    }

    fn stop_frame_timer(&self) {
        unsafe {
            KillTimer(self.controller_hwnd, TIMER_FRAME);
        }
    }

    fn min_step_ms(&self) -> u32 {
        if self.config.max_fps == 0 {
            0
        } else {
            1000 / self.config.max_fps.max(1)
        }
    }

    fn clamp_delay(&self, raw_delay_ms: u32) -> u32 {
        if self.config.max_fps == 0 {
            raw_delay_ms.max(16)
        } else {
            let min_interval = (1000 / self.config.max_fps.max(1)).max(16);
            raw_delay_ms.max(min_interval)
        }
    }

    fn save_if_enabled(&self) {
        if self.persist_config {
            if let Err(e) = self.config.save() {
                log_line(&format!("WARN: save config failed: {e}"));
            }
        }
    }

    fn load_media(&mut self, path: &PathBuf) {
        let mgr_cloned = self.presenter.dxgi_manager().cloned();
        match WallpaperMedia::open(path, mgr_cloned.as_ref()) {
            Ok(mut media) => {
                log_line(&format!(
                    "INFO: loaded '{}' ({}x{}, static={}, hw_zero_copy={})",
                    path.display(),
                    media.width,
                    media.height,
                    media.is_static(),
                    media.is_hw_video()
                ));
                match media.next_frame(self.min_step_ms()) {
                    Ok(info) => {
                        if let Err(e) = media.present_to(&mut self.presenter, self.config.scale) {
                            log_line(&format!("ERROR: first frame present failed: {e}"));
                            return;
                        }
                        self.frames_rendered += 1;
                        let is_static = info.is_static;
                        let delay = self.clamp_delay(info.delay_ms);
                        self.media = Some(media);
                        self.config.image_path = Some(path.clone());
                        self.save_if_enabled();
                        if is_static || self.paused {
                            self.stop_frame_timer();
                        } else {
                            self.schedule_frame(delay);
                        }
                    }
                    Err(e) => log_line(&format!("ERROR: first frame failed: {e}")),
                }
            }
            Err(e) => log_line(&format!("ERROR: open media failed: {e}")),
        }
    }

    fn rerender_current(&mut self) {
        if let Some(media) = self.media.as_ref() {
            if let Err(e) = media.present_to(&mut self.presenter, self.config.scale) {
                log_line(&format!("WARN: present_to failed: {e}"));
            }
        }
    }

    fn on_frame_tick(&mut self) {
        if self.paused {
            self.stop_frame_timer();
            return;
        }
        let min_step_ms = self.min_step_ms();
        let Some(media) = self.media.as_mut() else {
            self.stop_frame_timer();
            return;
        };
        if media.is_static() {
            self.stop_frame_timer();
            return;
        }

        if self.config.pause_on_cover && is_desktop_covered(self.wallpaper_hwnd) {
            if !self.covered {
                self.covered = true;
                log_line("INFO: desktop covered -> auto-paused rendering");
            }
            self.covered_ticks += 1;
            self.schedule_frame(COVERED_POLL_MS);
            return;
        }
        if self.covered {
            self.covered = false;
            log_line("INFO: desktop visible -> resumed rendering");
        }

        match media.next_frame(min_step_ms) {
            Ok(info) => {
                if let Err(e) = media.present_to(&mut self.presenter, self.config.scale) {
                    log_line(&format!("ERROR: present failed: {e}"));
                    self.stop_frame_timer();
                    return;
                }
                self.frames_rendered += 1;
                if info.is_static {
                    self.stop_frame_timer();
                } else {
                    let delay = self.clamp_delay(info.delay_ms);
                    self.schedule_frame(delay);
                }
            }
            Err(e) => {
                log_line(&format!("ERROR: frame decode failed: {e}"));
                self.stop_frame_timer();
            }
        }
    }

    fn on_display_change(&mut self) {
        if let Err(e) = self.desktop.reposition(self.wallpaper_hwnd) {
            log_line(&format!("WARN: reposition on display change failed: {e}"));
            return;
        }
        let w = self.desktop.rect.w as u32;
        let h = self.desktop.rect.h as u32;
        if let Err(e) = self.presenter.resize(w, h) {
            log_line(&format!("WARN: SwapChain resize failed: {e}"));
            return;
        }
        self.rerender_current();
        log_line(&format!("INFO: display resized to {w}x{h}"));
    }

    fn handle_command(&mut self, cmd: usize) {
        match cmd {
            CMD_PAUSE_TOGGLE => {
                self.paused = !self.paused;
                if self.paused {
                    self.stop_frame_timer();
                    log_line("INFO: paused by user");
                } else if let Some(m) = self.media.as_ref() {
                    if !m.is_static() {
                        self.schedule_frame(16);
                        log_line("INFO: resumed by user");
                    }
                }
            }
            CMD_FPS_ORIG | CMD_FPS_15 | CMD_FPS_10 | CMD_FPS_5 => {
                self.config.max_fps = match cmd {
                    CMD_FPS_ORIG => 0,
                    CMD_FPS_15 => 15,
                    CMD_FPS_10 => 10,
                    _ => 5,
                };
                self.save_if_enabled();
                log_line(&format!("INFO: max_fps set to {}", self.config.max_fps));
            }
            CMD_SCALE_FILL | CMD_SCALE_FIT => {
                self.config.scale = if cmd == CMD_SCALE_FILL {
                    ScaleMode::Fill
                } else {
                    ScaleMode::Fit
                };
                self.save_if_enabled();
                self.rerender_current();
            }
            CMD_PAUSE_COVER => {
                self.config.pause_on_cover = !self.config.pause_on_cover;
                self.save_if_enabled();
                if !self.config.pause_on_cover && self.covered {
                    self.covered = false;
                    self.schedule_frame(16);
                }
            }
            CMD_AUTOSTART => {
                let enable = !config::is_autostart_enabled();
                if let Err(e) = set_autostart(enable) {
                    log_line(&format!("WARN: set_autostart({enable}) failed: {e}"));
                }
            }
            CMD_EXIT => unsafe {
                PostQuitMessage(0);
            },
            _ => {}
        }
    }
}

unsafe extern "system" fn wallpaper_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            EndPaint(hwnd, &ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn controller_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            if wparam == TIMER_FRAME {
                with_app(|app| app.on_frame_tick());
            } else if wparam == TIMER_SELF_TEST {
                KillTimer(hwnd, TIMER_SELF_TEST);
                with_app(|app| {
                    let secs = app.started_at.elapsed().as_secs_f64();
                    log_line(&format!(
                        "INFO: self-test finished ({secs:.2}s, frames_rendered={}, covered_ticks={}, mode='{}')",
                        app.frames_rendered,
                        app.covered_ticks,
                        app.desktop.mode.as_str()
                    ));
                });
                PostQuitMessage(0);
            }
            0
        }
        WM_TRAY_ICON => {
            if (lparam as u32) == WM_RBUTTONUP {
                with_app(|app| show_context_menu(hwnd, &app.config, app.paused));
            }
            0
        }
        WM_COMMAND => {
            let cmd = wparam & 0xFFFF;
            if cmd == CMD_OPEN_FILE {
                // Run the file dialog out-of-process so the daemon never permanently loads
                // 120+ File Explorer / Shell Extension DLLs into memory.
                if let Some(path) = pick_image_file_out_of_process() {
                    with_app(|app| {
                        app.paused = false;
                        app.load_media(&path);
                    });
                }
            } else {
                with_app(|app| app.handle_command(cmd));
            }
            0
        }
        WM_DISPLAYCHANGE => {
            with_app(|app| app.on_display_change());
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn register_window_class(
    hinst: *mut std::ffi::c_void,
    name: &str,
    wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> Result<(), String> {
    let cls_name = to_wide_null(name);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: cls_name.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(format!("RegisterClassExW({name}) failed"));
    }
    Ok(())
}

fn main() {
    // Helper subprocess mode for picking a media file without bloating the background daemon.
    if std::env::args().any(|a| a == "--pick-file") {
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        if let Some(path) = pick_image_file(ptr::null_mut()) {
            let _ = writeln!(std::io::stdout(), "{}", path.to_string_lossy());
            std::process::exit(0);
        }
        std::process::exit(1);
    }

    let cli = parse_args();
    init_logger(cli.log_stdout);
    log_line("INFO: rustwall-mini starting");

    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let mutex_handle = if cli.self_test_secs.is_none() {
        let name = to_wide_null(MUTEX_NAME);
        let h = unsafe { CreateMutexW(ptr::null(), 1, name.as_ptr()) };
        if !h.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            log_line("INFO: another instance is already running, exiting");
            unsafe { CloseHandle(h) };
            return;
        }
        h
    } else {
        ptr::null_mut()
    };

    let mut cfg = Config::load();
    if let Some(fps) = cli.max_fps {
        cfg.max_fps = fps;
    }
    if let Some(scale) = cli.scale {
        cfg.scale = scale;
    }
    if cli.no_pause_on_cover {
        cfg.pause_on_cover = false;
    }
    let initial_image = cli.image_path.clone().or_else(|| cfg.image_path.clone());
    let persist_config = cli.self_test_secs.is_none();

    if let Err(e) = video::init_mf() {
        log_line(&format!("FATAL: Media Foundation init failed: {e}"));
        std::process::exit(1);
    }

    let mut desktop = match DesktopHost::discover() {
        Ok(d) => d,
        Err(e) => {
            log_line(&format!("FATAL: desktop discovery failed: {e}"));
            video::shutdown_mf();
            if !mutex_handle.is_null() {
                unsafe { CloseHandle(mutex_handle) };
            }
            std::process::exit(1);
        }
    };
    log_line(&format!(
        "INFO: desktop mode={} virtual={}x{}@({},{}) progman=0x{:X} parent=0x{:X}",
        desktop.mode.as_str(),
        desktop.rect.w,
        desktop.rect.h,
        desktop.rect.x,
        desktop.rect.y,
        desktop.progman as usize,
        desktop.parent as usize
    ));

    let hinst = unsafe { GetModuleHandleW(ptr::null()) };
    if let Err(e) = register_window_class(hinst, WALLPAPER_CLASS, wallpaper_wndproc) {
        log_line(&format!("FATAL: {e}"));
        video::shutdown_mf();
        std::process::exit(1);
    }
    if let Err(e) = register_window_class(hinst, CONTROLLER_CLASS, controller_wndproc) {
        log_line(&format!("FATAL: {e}"));
        video::shutdown_mf();
        std::process::exit(1);
    }

    let wallpaper_hwnd = match desktop.create_wallpaper_window(hinst, WALLPAPER_CLASS) {
        Ok(h) => h,
        Err(e) => {
            log_line(&format!("FATAL: create_wallpaper_window failed: {e}"));
            video::shutdown_mf();
            std::process::exit(1);
        }
    };
    log_line(&format!(
        "INFO: created wallpaper_hwnd=0x{:X} directly under parent=0x{:X}",
        wallpaper_hwnd as usize, desktop.parent as usize
    ));

    let ctrl_cls = to_wide_null(CONTROLLER_CLASS);
    let ctrl_title = to_wide_null("RustWallMiniCtrl");
    let controller_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            ctrl_cls.as_ptr(),
            ctrl_title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };
    if controller_hwnd.is_null() {
        log_line("FATAL: CreateWindowExW(controller) failed");
        unsafe { DestroyWindow(wallpaper_hwnd) };
        video::shutdown_mf();
        std::process::exit(1);
    }

    let presenter = match D3dPresenter::new(
        wallpaper_hwnd,
        desktop.rect.w as u32,
        desktop.rect.h as u32,
    ) {
        Ok(p) => p,
        Err(e) => {
            log_line(&format!("FATAL: D3dPresenter failed: {e}"));
            unsafe {
                DestroyWindow(controller_hwnd);
                DestroyWindow(wallpaper_hwnd);
            }
            desktop::restore_desktop(desktop.progman, desktop.parent);
            video::shutdown_mf();
            std::process::exit(1);
        }
    };
    log_line(&format!(
        "INFO: D3D11 + DirectComposition initialized (dxgi_manager={})",
        presenter.dxgi_manager().is_some()
    ));

    let mut tray_icon = if !cli.no_tray {
        Some(TrayIcon::add(controller_hwnd))
    } else {
        None
    };

    APP_STATE.with(|cell| {
        *cell.borrow_mut() = Some(Box::new(AppState {
            config: cfg,
            persist_config,
            desktop,
            wallpaper_hwnd,
            controller_hwnd,
            presenter,
            media: None,
            paused: false,
            covered: false,
            frames_rendered: 0,
            covered_ticks: 0,
            started_at: Instant::now(),
        }));
    });

    if let Some(path) = initial_image {
        with_app(|app| app.load_media(&path));
    } else {
        log_line("INFO: no image selected yet; waiting via tray menu");
    }

    if let Some(secs) = cli.self_test_secs {
        unsafe {
            SetTimer(controller_hwnd, TIMER_SELF_TEST, (secs * 1000) as u32, None);
        }
    }

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(t) = tray_icon.as_mut() {
        t.remove();
    }
    drop(tray_icon);

    let taken = APP_STATE.with(|cell| cell.borrow_mut().take());
    if let Some(app) = taken {
        app.stop_frame_timer();
        let wallpaper_hwnd = app.wallpaper_hwnd;
        let controller_hwnd = app.controller_hwnd;
        let progman = app.desktop.progman;
        let parent = app.desktop.parent;
        // Drop app (VideoMedia + D3dPresenter + IMFDXGIDeviceManager) BEFORE MFShutdown.
        drop(app);
        unsafe {
            DestroyWindow(wallpaper_hwnd);
            DestroyWindow(controller_hwnd);
        }
        desktop::restore_desktop(progman, parent);
    }
    video::shutdown_mf();

    if !mutex_handle.is_null() {
        unsafe { CloseHandle(mutex_handle) };
    }
    log_line("INFO: rustwall-mini exited cleanly");
}

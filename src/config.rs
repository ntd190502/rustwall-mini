use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};

const APP_DIR_NAME: &str = "rustwall-mini";
const CONFIG_FILE_NAME: &str = "config.ini";
const LOG_FILE_NAME: &str = "rustwall.log";
const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE_NAME: &str = "RustWallMini";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    Fill,
    Fit,
}

impl ScaleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ScaleMode::Fill => "fill",
            ScaleMode::Fit => "fit",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fill" | "cover" => Some(ScaleMode::Fill),
            "fit" | "contain" => Some(ScaleMode::Fit),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub image_path: Option<PathBuf>,
    /// 0 = Original frame delay, otherwise cap at this FPS (e.g. 5, 10, 15).
    pub max_fps: u32,
    pub scale: ScaleMode,
    pub pause_on_cover: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            image_path: None,
            max_fps: 10,
            scale: ScaleMode::Fill,
            pause_on_cover: true,
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(APP_DIR_NAME)
}

pub fn config_path() -> PathBuf {
    app_data_dir().join(CONFIG_FILE_NAME)
}

pub fn log_path() -> PathBuf {
    app_data_dir().join(LOG_FILE_NAME)
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        let Ok(content) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut cfg = Self::default();
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "image_path" => {
                    if !val.is_empty() {
                        cfg.image_path = Some(PathBuf::from(val));
                    }
                }
                "max_fps" => {
                    if let Ok(fps) = val.parse::<u32>() {
                        cfg.max_fps = fps;
                    }
                }
                "scale" => {
                    if let Some(mode) = ScaleMode::from_str(val) {
                        cfg.scale = mode;
                    }
                }
                "pause_on_cover" => {
                    cfg.pause_on_cover = parse_bool(val, cfg.pause_on_cover);
                }
                _ => {}
            }
        }
        cfg
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = app_data_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("create config dir failed: {e}"))?;
        let path = config_path();
        let img = self
            .image_path
            .as_deref()
            .map(Path::to_string_lossy)
            .unwrap_or_default();
        let content = format!(
            "image_path={img}\nmax_fps={}\nscale={}\npause_on_cover={}\n",
            self.max_fps,
            self.scale.as_str(),
            if self.pause_on_cover { 1 } else { 0 }
        );
        fs::write(&path, content).map_err(|e| format!("write config failed: {e}"))?;
        Ok(())
    }
}

fn parse_bool(val: &str, default: bool) -> bool {
    match val.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let subkey = to_wide_null(RUN_KEY_PATH);
        let name = to_wide_null(RUN_VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
            != ERROR_SUCCESS
        {
            return false;
        }
        let mut val_type: u32 = 0;
        let mut data_len: u32 = 0;
        let res = RegQueryValueExW(
            hkey,
            name.as_ptr(),
            ptr::null(),
            &mut val_type,
            ptr::null_mut(),
            &mut data_len,
        );
        RegCloseKey(hkey);
        res == ERROR_SUCCESS && data_len > 0
    }
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    unsafe {
        let subkey = to_wide_null(RUN_KEY_PATH);
        let name = to_wide_null(RUN_VALUE_NAME);
        let mut hkey: HKEY = ptr::null_mut();
        let status = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if status != ERROR_SUCCESS {
            return Err(format!("RegOpenKeyExW failed: {status}"));
        }

        let result = if enable {
            let exe = std::env::current_exe()
                .map_err(|e| format!("current_exe failed: {e}"))?;
            let quoted = format!("\"{}\"", exe.to_string_lossy());
            let wide = to_wide_null(&quoted);
            let bytes_len = (wide.len() * std::mem::size_of::<u16>()) as u32;
            let st = RegSetValueExW(
                hkey,
                name.as_ptr(),
                0,
                REG_SZ,
                wide.as_ptr() as *const u8,
                bytes_len,
            );
            if st == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed: {st}"))
            }
        } else {
            let st = RegDeleteValueW(hkey, name.as_ptr());
            if st == ERROR_SUCCESS || st == 2 {
                // ERROR_FILE_NOT_FOUND == 2
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed: {st}"))
            }
        };

        RegCloseKey(hkey);
        result
    }
}

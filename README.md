# rustwall-mini

Hình nền động siêu nhẹ viết bằng **Rust thuần** cho Windows — 1 file `.exe` duy nhất, không Chromium/WebView2, không DLL tiêm vào `explorer.exe`.

An ultra-lightweight single-binary **pure Rust** animated wallpaper utility for Windows (**GIF, Animated WebP, MP4 H.264/HEVC**, static PNG/JPG) with streaming O(1)-RAM decoding and on-demand low-FPS rendering.

## Điểm nổi bật / Features

- **Streaming O(1)-RAM decoding:** Không giải nén toàn bộ frame GIF lên RAM/VRAM, không nạp cả file `.mp4` vào RAM — chỉ giữ đúng 1 canvas frame + 1 DIBSection BGRA.
- **Native `.mp4` (Windows Media Foundation):** Bật `MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS` giải mã phần cứng, tắt sạch luồng audio, bỏ frame thừa theo `pts` khi cap FPS để chạy đúng tốc độ thực, tự lặp ở EOF, **0 DLL ngoài**.
- **On-demand low-FPS render:** Ngủ đông đúng bằng `delay` giữa các frame (mặc định khóa trần **10 FPS**, hỗ trợ **5 / 10 / 15 FPS / Gốc**). Ảnh tĩnh hoặc khi pause đứng yên ở `0%` CPU/GPU.
- **Auto-pause khi bị che:** Tự đóng băng timer khi có cửa sổ maximized / fullscreen / game / khóa màn hình (`SHQueryUserNotificationState` + occlusion check).
- **Hỗ trợ Windows 11 24H2 / 25H2 (Raised Desktop):** Tự nhận diện `Progman` có `WS_EX_NOREDIRECTIONBITMAP` để kẹp `WS_EX_LAYERED` ngay dưới `SHELLDLL_DefView`, tự fallback `WorkerW` cho Windows 10 / Windows 11 ≤23H2.
- **Pure Win32 System Tray:** Chọn ảnh động, Pause/Resume, Cap FPS, Fill/Fit, Tự pause khi bị che, Khởi động cùng Windows, Thoát.

## Cấu hình / Config

Lưu tại `%APPDATA%\rustwall-mini\config.ini`, log tại `%APPDATA%\rustwall-mini\rustwall.log`.

## CLI

```powershell
.\rustwall-mini.exe [duong_dan_anh] [--max-fps 10] [--scale fill|fit] [--no-pause-on-cover] [--no-tray] [--log-stdout]
```

## Build

```powershell
cargo test
cargo build --release
```

Bản MSVC tĩnh (`+crt-static`) được build tự động qua GitHub Actions khi push hoặc gắn tag `v*`.

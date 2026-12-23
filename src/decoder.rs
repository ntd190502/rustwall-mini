use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use gif::{ColorOutput, DecodeOptions, Decoder, DisposalMethod};
use image_webp::WebPDecoder;
use windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager;

use crate::config::ScaleMode;
use crate::render::D3dPresenter;
use crate::video::{VideoFrame, VideoMedia};

#[derive(Clone)]
struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Gif,
    AnimatedWebP,
    Video,
    Static,
}

pub struct FrameInfo {
    pub delay_ms: u32,
    pub is_static: bool,
}

enum DecoderState {
    Gif {
        decoder: Decoder<Cursor<SharedBytes>>,
        prev_backup: Option<Vec<u8>>,
        last_dispose: DisposalMethod,
        last_rect: (usize, usize, usize, usize),
    },
    AnimatedWebP {
        decoder: WebPDecoder<Cursor<SharedBytes>>,
        frame_buf: Vec<u8>,
        has_alpha: bool,
    },
    Video(VideoMedia),
    Static,
}

pub struct WallpaperMedia {
    bytes: Option<SharedBytes>,
    kind: MediaKind,
    pub width: usize,
    pub height: usize,
    canvas: Vec<u8>, // RGBA8 for images/GIF/WebP; unused for Video
    state: DecoderState,
}

fn is_video_path(path: &Path) -> bool {
    let mut header = [0u8; 16];
    if let Ok(mut f) = File::open(path) {
        if let Ok(n) = f.read(&mut header) {
            if n >= 8 && &header[4..8] == b"ftyp" {
                return true;
            }
        }
    }
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "m4v" | "mov")
    )
}

impl WallpaperMedia {
    pub fn open(
        path: &Path,
        dxgi_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Self, String> {
        if is_video_path(path) {
            let video = VideoMedia::open(path, dxgi_manager)?;
            let width = video.width;
            let height = video.height;
            return Ok(Self {
                bytes: None,
                kind: MediaKind::Video,
                width,
                height,
                canvas: Vec::new(),
                state: DecoderState::Video(video),
            });
        }
        let raw = fs::read(path).map_err(|e| format!("read file failed ({}): {e}", path.display()))?;
        let bytes = SharedBytes(Arc::new(raw));
        Self::from_bytes(bytes)
    }

    pub fn is_hw_video(&self) -> bool {
        match &self.state {
            DecoderState::Video(v) => v.is_hw_zero_copy(),
            _ => false,
        }
    }

    #[cfg(test)]
    pub fn from_vec(raw: Vec<u8>) -> Result<Self, String> {
        Self::from_bytes(SharedBytes(Arc::new(raw)))
    }

    fn from_bytes(bytes: SharedBytes) -> Result<Self, String> {
        let data = bytes.as_ref();
        if data.len() >= 6 && (&data[..6] == b"GIF87a" || &data[..6] == b"GIF89a") {
            return Self::open_gif(bytes);
        }
        if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
            return Self::open_webp(bytes);
        }
        if data.len() >= 8 && &data[..8] == b"\x89PNG\r\n\x1a\n" {
            return Self::open_png(bytes);
        }
        if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
            return Self::open_jpeg(bytes);
        }
        Err("Unsupported image format (supported: GIF, WebP, PNG, JPG)".to_string())
    }

    fn new_gif_decoder(bytes: &SharedBytes) -> Result<Decoder<Cursor<SharedBytes>>, String> {
        let mut opts = DecodeOptions::new();
        opts.set_color_output(ColorOutput::RGBA);
        opts.read_info(Cursor::new(bytes.clone()))
            .map_err(|e| format!("gif decode header failed: {e}"))
    }

    fn open_gif(bytes: SharedBytes) -> Result<Self, String> {
        let decoder = Self::new_gif_decoder(&bytes)?;
        let width = decoder.width() as usize;
        let height = decoder.height() as usize;
        if width == 0 || height == 0 {
            return Err("invalid gif dimensions (0x0)".to_string());
        }
        let canvas = vec![0u8; width * height * 4];
        Ok(Self {
            bytes: Some(bytes),
            kind: MediaKind::Gif,
            width,
            height,
            canvas,
            state: DecoderState::Gif {
                decoder,
                prev_backup: None,
                last_dispose: DisposalMethod::Any,
                last_rect: (0, 0, 0, 0),
            },
        })
    }

    fn open_webp(bytes: SharedBytes) -> Result<Self, String> {
        let mut decoder = WebPDecoder::new(Cursor::new(bytes.clone()))
            .map_err(|e| format!("webp decode header failed: {e}"))?;
        let (w, h) = decoder.dimensions();
        let width = w as usize;
        let height = h as usize;
        if width == 0 || height == 0 {
            return Err("invalid webp dimensions (0x0)".to_string());
        }
        let has_alpha = decoder.has_alpha();
        let bpp = if has_alpha { 4 } else { 3 };

        if decoder.is_animated() {
            let buf_size = decoder
                .output_buffer_size()
                .ok_or_else(|| "webp frame buffer size overflow".to_string())?;
            let canvas = vec![0u8; width * height * 4];
            Ok(Self {
                bytes: Some(bytes),
                kind: MediaKind::AnimatedWebP,
                width,
                height,
                canvas,
                state: DecoderState::AnimatedWebP {
                    decoder,
                    frame_buf: vec![0u8; buf_size],
                    has_alpha,
                },
            })
        } else {
            let mut raw = vec![0u8; width * height * bpp];
            decoder
                .read_image(&mut raw)
                .map_err(|e| format!("webp static decode failed: {e}"))?;
            let canvas = to_rgba(&raw, width, height, has_alpha);
            Ok(Self {
                bytes: Some(bytes),
                kind: MediaKind::Static,
                width,
                height,
                canvas,
                state: DecoderState::Static,
            })
        }
    }

    fn open_png(bytes: SharedBytes) -> Result<Self, String> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes.clone()));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder
            .read_info()
            .map_err(|e| format!("png header decode failed: {e}"))?;
        let buf_len = reader
            .output_buffer_size()
            .ok_or_else(|| "png buffer size overflow".to_string())?;
        let mut buf = vec![0u8; buf_len];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|e| format!("png frame decode failed: {e}"))?;
        let width = info.width as usize;
        let height = info.height as usize;
        let src = &buf[..info.buffer_size()];
        let canvas = match info.color_type {
            png::ColorType::Rgba => src.to_vec(),
            png::ColorType::Rgb => to_rgba(src, width, height, false),
            png::ColorType::GrayscaleAlpha => {
                let mut out = Vec::with_capacity(width * height * 4);
                for chunk in src.chunks_exact(2) {
                    out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
                }
                out
            }
            png::ColorType::Grayscale => {
                let mut out = Vec::with_capacity(width * height * 4);
                for &g in src {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
                out
            }
            png::ColorType::Indexed => {
                return Err("unexpected indexed png after normalization".to_string());
            }
        };
        Ok(Self {
            bytes: Some(bytes),
            kind: MediaKind::Static,
            width,
            height,
            canvas,
            state: DecoderState::Static,
        })
    }

    fn open_jpeg(bytes: SharedBytes) -> Result<Self, String> {
        let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(bytes.clone()));
        let pixels = decoder
            .decode()
            .map_err(|e| format!("jpeg decode failed: {e}"))?;
        let info = decoder
            .info()
            .ok_or_else(|| "missing jpeg info".to_string())?;
        let width = info.width as usize;
        let height = info.height as usize;
        let canvas = match info.pixel_format {
            jpeg_decoder::PixelFormat::RGB24 => to_rgba(&pixels, width, height, false),
            jpeg_decoder::PixelFormat::L8 => {
                let mut out = Vec::with_capacity(width * height * 4);
                for &g in &pixels {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
                out
            }
            other => return Err(format!("unsupported jpeg pixel format: {other:?}")),
        };
        Ok(Self {
            bytes: Some(bytes),
            kind: MediaKind::Static,
            width,
            height,
            canvas,
            state: DecoderState::Static,
        })
    }

    pub fn is_static(&self) -> bool {
        self.kind == MediaKind::Static
    }

    pub fn next_frame(&mut self, min_step_ms: u32) -> Result<FrameInfo, String> {
        match &mut self.state {
            DecoderState::Static => Ok(FrameInfo {
                delay_ms: 0,
                is_static: true,
            }),
            DecoderState::Video(video) => {
                let delay_ms = video.next_frame(min_step_ms)?;
                self.width = video.width;
                self.height = video.height;
                Ok(FrameInfo {
                    delay_ms,
                    is_static: false,
                })
            }
            DecoderState::Gif {
                decoder,
                prev_backup,
                last_dispose,
                last_rect,
            } => {
                // Apply previous frame disposal before compositing the next frame.
                match *last_dispose {
                    DisposalMethod::Background => {
                        clear_rect(&mut self.canvas, self.width, self.height, *last_rect);
                    }
                    DisposalMethod::Previous => {
                        if let Some(backup) = prev_backup.as_ref() {
                            self.canvas.copy_from_slice(backup);
                        }
                    }
                    DisposalMethod::Any | DisposalMethod::Keep => {}
                }

                let frame_opt = decoder
                    .read_next_frame()
                    .map_err(|e| format!("gif frame decode failed: {e}"))?;

                let Some(frame) = frame_opt else {
                    // End of GIF stream -> rewind from in-memory bytes and read frame 0.
                    let raw = self.bytes.as_ref().ok_or_else(|| "missing gif bytes".to_string())?;
                    *decoder = Self::new_gif_decoder(raw)?;
                    self.canvas.fill(0);
                    *last_dispose = DisposalMethod::Any;
                    *last_rect = (0, 0, 0, 0);
                    let first = decoder
                        .read_next_frame()
                        .map_err(|e| format!("gif loop frame decode failed: {e}"))?
                        .ok_or_else(|| "gif contains no frames".to_string())?;
                    composite_gif_frame(
                        &mut self.canvas,
                        self.width,
                        self.height,
                        prev_backup,
                        first,
                        last_dispose,
                        last_rect,
                    );
                    let delay_ms = normalize_gif_delay(first.delay);
                    return Ok(FrameInfo {
                        delay_ms,
                        is_static: false,
                    });
                };

                composite_gif_frame(
                    &mut self.canvas,
                    self.width,
                    self.height,
                    prev_backup,
                    frame,
                    last_dispose,
                    last_rect,
                );
                let delay_ms = normalize_gif_delay(frame.delay);
                Ok(FrameInfo {
                    delay_ms,
                    is_static: false,
                })
            }
            DecoderState::AnimatedWebP {
                decoder,
                frame_buf,
                has_alpha,
            } => {
                let delay = match decoder.read_frame(frame_buf) {
                    Ok(ms) => ms,
                    Err(image_webp::DecodingError::NoMoreFrames) => {
                        let raw = self.bytes.as_ref().ok_or_else(|| "missing webp bytes".to_string())?;
                        let mut fresh = WebPDecoder::new(Cursor::new(raw.clone()))
                            .map_err(|e| format!("webp loop reopen failed: {e}"))?;
                        fresh
                            .read_frame(frame_buf)
                            .map_err(|e| format!("webp loop frame decode failed: {e}"))
                            .map(|ms| {
                                *decoder = fresh;
                                ms
                            })?
                    }
                    Err(e) => return Err(format!("webp frame decode failed: {e}")),
                };

                copy_to_rgba(frame_buf, &mut self.canvas, self.width, self.height, *has_alpha);
                let delay_ms = if delay == 0 { 100 } else { delay.max(20) };
                Ok(FrameInfo {
                    delay_ms,
                    is_static: false,
                })
            }
        }
    }

    pub fn present_to(&self, presenter: &mut D3dPresenter, scale: ScaleMode) -> Result<(), String> {
        match &self.state {
            DecoderState::Video(video) => match video.current_frame() {
                Some(VideoFrame::GpuTexture(tex, slice)) => {
                    presenter.present_texture(tex, slice, video.width as u32, video.height as u32, scale)
                }
                Some(VideoFrame::CpuBgra(bgra)) => presenter.present_cpu_rgba_or_bgra(
                    bgra,
                    video.width as u32,
                    video.height as u32,
                    true,
                    scale,
                ),
                None => Ok(()),
            },
            _ => presenter.present_cpu_rgba_or_bgra(
                &self.canvas,
                self.width as u32,
                self.height as u32,
                false,
                scale,
            ),
        }
    }

    #[cfg(test)]
    pub fn render_to_bgra(&self, dst_bgra: &mut [u8], dst_w: usize, dst_h: usize, scale: ScaleMode) {
        match &self.state {
            DecoderState::Video(video) => {
                if let Some(VideoFrame::CpuBgra(bgra)) = video.current_frame() {
                    blit_pixels_to_bgra(
                        bgra,
                        video.width,
                        video.height,
                        true,
                        dst_bgra,
                        dst_w,
                        dst_h,
                        scale,
                    );
                }
            }
            _ => blit_pixels_to_bgra(
                &self.canvas,
                self.width,
                self.height,
                false,
                dst_bgra,
                dst_w,
                dst_h,
                scale,
            ),
        }
    }
}

fn normalize_gif_delay(centiseconds: u16) -> u32 {
    let ms = (centiseconds as u32) * 10;
    if ms < 20 { 100 } else { ms }
}

fn clear_rect(
    canvas: &mut [u8],
    cw: usize,
    ch: usize,
    (left, top, w, h): (usize, usize, usize, usize),
) {
    let x_end = (left + w).min(cw);
    let y_end = (top + h).min(ch);
    for y in top..y_end {
        let row_start = (y * cw + left) * 4;
        let row_end = (y * cw + x_end) * 4;
        canvas[row_start..row_end].fill(0);
    }
}

fn composite_gif_frame(
    canvas: &mut [u8],
    cw: usize,
    ch: usize,
    prev_backup: &mut Option<Vec<u8>>,
    frame: &gif::Frame<'_>,
    last_dispose: &mut DisposalMethod,
    last_rect: &mut (usize, usize, usize, usize),
) {
    let left = frame.left as usize;
    let top = frame.top as usize;
    let fw = frame.width as usize;
    let fh = frame.height as usize;

    if frame.dispose == DisposalMethod::Previous {
        let buf = prev_backup.get_or_insert_with(|| vec![0u8; canvas.len()]);
        if buf.len() != canvas.len() {
            buf.resize(canvas.len(), 0);
        }
        buf.copy_from_slice(canvas);
    }

    let x_end = (left + fw).min(cw);
    let y_end = (top + fh).min(ch);
    let buf = frame.buffer.as_ref();

    for y in top..y_end {
        let fy = y - top;
        for x in left..x_end {
            let fx = x - left;
            let si = (fy * fw + fx) * 4;
            if si + 3 >= buf.len() {
                continue;
            }
            let a = buf[si + 3];
            if a == 0 {
                continue;
            }
            let di = (y * cw + x) * 4;
            if a == 255 {
                canvas[di] = buf[si];
                canvas[di + 1] = buf[si + 1];
                canvas[di + 2] = buf[si + 2];
                canvas[di + 3] = 255;
            } else {
                let inv = 255 - a as u32;
                let a32 = a as u32;
                canvas[di] = ((buf[si] as u32 * a32 + canvas[di] as u32 * inv) / 255) as u8;
                canvas[di + 1] =
                    ((buf[si + 1] as u32 * a32 + canvas[di + 1] as u32 * inv) / 255) as u8;
                canvas[di + 2] =
                    ((buf[si + 2] as u32 * a32 + canvas[di + 2] as u32 * inv) / 255) as u8;
                canvas[di + 3] = 255;
            }
        }
    }

    *last_dispose = frame.dispose;
    *last_rect = (left, top, fw, fh);
}

fn to_rgba(src: &[u8], w: usize, h: usize, has_alpha: bool) -> Vec<u8> {
    let mut dst = vec![0u8; w * h * 4];
    copy_to_rgba(src, &mut dst, w, h, has_alpha);
    dst
}

fn copy_to_rgba(src: &[u8], dst: &mut [u8], w: usize, h: usize, has_alpha: bool) {
    let count = w * h;
    if has_alpha {
        let len = (count * 4).min(src.len()).min(dst.len());
        dst[..len].copy_from_slice(&src[..len]);
    } else {
        for i in 0..count {
            let si = i * 3;
            let di = i * 4;
            if si + 2 < src.len() && di + 3 < dst.len() {
                dst[di] = src[si];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si + 2];
                dst[di + 3] = 255;
            }
        }
    }
}

/// Scales RGBA8 or BGRA8 source directly into BGRA8 buffer (kept for CPU unit tests).
#[cfg(test)]
pub fn blit_pixels_to_bgra(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_is_bgra: bool,
    dst_bgra: &mut [u8],
    dst_w: usize,
    dst_h: usize,
    scale: ScaleMode,
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    if dst_bgra.len() < dst_w * dst_h * 4 || src.len() < src_w * src_h * 4 {
        return;
    }

    let (sx_offset, sy_offset, draw_w, draw_h, src_x0, src_y0, src_crop_w, src_crop_h) =
        match scale {
            ScaleMode::Fill => {
                let src_ratio = src_w as f64 / src_h as f64;
                let dst_ratio = dst_w as f64 / dst_h as f64;
                if src_ratio > dst_ratio {
                    let crop_w = ((src_h as f64 * dst_ratio).round() as usize).clamp(1, src_w);
                    let x0 = (src_w - crop_w) / 2;
                    (0, 0, dst_w, dst_h, x0, 0, crop_w, src_h)
                } else {
                    let crop_h = ((src_w as f64 / dst_ratio).round() as usize).clamp(1, src_h);
                    let y0 = (src_h - crop_h) / 2;
                    (0, 0, dst_w, dst_h, 0, y0, src_w, crop_h)
                }
            }
            ScaleMode::Fit => {
                dst_bgra[..dst_w * dst_h * 4].fill(0);
                let src_ratio = src_w as f64 / src_h as f64;
                let dst_ratio = dst_w as f64 / dst_h as f64;
                if src_ratio > dst_ratio {
                    let dh = ((dst_w as f64 / src_ratio).round() as usize).clamp(1, dst_h);
                    let dy = (dst_h - dh) / 2;
                    (0, dy, dst_w, dh, 0, 0, src_w, src_h)
                } else {
                    let dw = ((dst_h as f64 * src_ratio).round() as usize).clamp(1, dst_w);
                    let dx = (dst_w - dw) / 2;
                    (dx, 0, dw, dst_h, 0, 0, src_w, src_h)
                }
            }
        };

    // Fast path: 1:1 exact dimensions
    if draw_w == src_w
        && draw_h == src_h
        && draw_w == dst_w
        && draw_h == dst_h
        && sx_offset == 0
        && sy_offset == 0
        && src_crop_w == src_w
        && src_crop_h == src_h
    {
        if src_is_bgra {
            let len = dst_w * dst_h * 4;
            dst_bgra[..len].copy_from_slice(&src[..len]);
        } else {
            for y in 0..dst_h {
                let row = y * dst_w * 4;
                for x in 0..dst_w {
                    let i = row + x * 4;
                    dst_bgra[i] = src[i + 2];
                    dst_bgra[i + 1] = src[i + 1];
                    dst_bgra[i + 2] = src[i];
                    dst_bgra[i + 3] = 255;
                }
            }
        }
        return;
    }

    // Fixed-point 16.16 bilinear sampling
    let max_sx = (src_w - 1) as i64;
    let max_sy = (src_h - 1) as i64;
    let step_x = if draw_w > 1 {
        (((src_crop_w.saturating_sub(1)) as u64) << 16) / ((draw_w - 1) as u64)
    } else {
        0
    };
    let step_y = if draw_h > 1 {
        (((src_crop_h.saturating_sub(1)) as u64) << 16) / ((draw_h - 1) as u64)
    } else {
        0
    };
    let base_x = (src_x0 as u64) << 16;
    let base_y = (src_y0 as u64) << 16;

    for dy in 0..draw_h {
        let sy_fp = base_y + (dy as u64) * step_y;
        let y0 = ((sy_fp >> 16) as i64).clamp(0, max_sy) as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let wy = (sy_fp & 0xFFFF) as u32;
        let iwy = 65536 - wy;

        let dst_row = ((sy_offset + dy) * dst_w + sx_offset) * 4;
        let src_row0 = y0 * src_w * 4;
        let src_row1 = y1 * src_w * 4;

        for dx in 0..draw_w {
            let sx_fp = base_x + (dx as u64) * step_x;
            let x0 = ((sx_fp >> 16) as i64).clamp(0, max_sx) as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = (sx_fp & 0xFFFF) as u32;
            let iwx = 65536 - wx;

            let p00 = src_row0 + x0 * 4;
            let p10 = src_row0 + x1 * 4;
            let p01 = src_row1 + x0 * 4;
            let p11 = src_row1 + x1 * 4;

            let w00 = (iwx as u64 * iwy as u64) >> 16;
            let w10 = (wx as u64 * iwy as u64) >> 16;
            let w01 = (iwx as u64 * wy as u64) >> 16;
            let w11 = (wx as u64 * wy as u64) >> 16;

            let c0 = (src[p00] as u64 * w00
                + src[p10] as u64 * w10
                + src[p01] as u64 * w01
                + src[p11] as u64 * w11)
                >> 16;
            let c1 = (src[p00 + 1] as u64 * w00
                + src[p10 + 1] as u64 * w10
                + src[p01 + 1] as u64 * w01
                + src[p11 + 1] as u64 * w11)
                >> 16;
            let c2 = (src[p00 + 2] as u64 * w00
                + src[p10 + 2] as u64 * w10
                + src[p01 + 2] as u64 * w01
                + src[p11 + 2] as u64 * w11)
                >> 16;

            let di = dst_row + dx * 4;
            if src_is_bgra {
                dst_bgra[di] = c0 as u8;
                dst_bgra[di + 1] = c1 as u8;
                dst_bgra[di + 2] = c2 as u8;
            } else {
                dst_bgra[di] = c2 as u8;
                dst_bgra[di + 1] = c1 as u8;
                dst_bgra[di + 2] = c0 as u8;
            }
            dst_bgra[di + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gif::{Encoder, Frame, Repeat};

    fn make_test_gif(w: u16, h: u16, frames: &[[u8; 4]]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = Encoder::new(&mut out, w, h, &[]).unwrap();
            enc.set_repeat(Repeat::Infinite).unwrap();
            for rgba in frames {
                let mut pixels = Vec::with_capacity((w as usize) * (h as usize) * 4);
                for _ in 0..(w as usize * h as usize) {
                    pixels.extend_from_slice(rgba);
                }
                let mut frame = Frame::from_rgba_speed(w, h, &mut pixels, 10);
                frame.delay = 10; // 100ms
                enc.write_frame(&frame).unwrap();
            }
        }
        out
    }

    #[test]
    fn gif_decodes_and_loops() {
        let data = make_test_gif(4, 4, &[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let mut media = WallpaperMedia::from_vec(data).unwrap();
        assert!(!media.is_static());

        let f1 = media.next_frame(0).unwrap();
        assert_eq!(f1.delay_ms, 100);
        let mut bgra = vec![0u8; 4 * 4 * 4];
        media.render_to_bgra(&mut bgra, 4, 4, ScaleMode::Fill);
        assert_eq!(bgra[2], 255); // R
        assert_eq!(bgra[0], 0);   // B

        let f2 = media.next_frame(0).unwrap();
        assert_eq!(f2.delay_ms, 100);
        media.render_to_bgra(&mut bgra, 4, 4, ScaleMode::Fill);
        assert_eq!(bgra[0], 255); // B
        assert_eq!(bgra[2], 0);   // R

        // Loop back to frame 1
        let f3 = media.next_frame(0).unwrap();
        assert_eq!(f3.delay_ms, 100);
        media.render_to_bgra(&mut bgra, 4, 4, ScaleMode::Fill);
        assert_eq!(bgra[2], 255);
        assert_eq!(bgra[0], 0);
    }

    #[test]
    fn blit_fit_adds_letterbox_bars() {
        let src = vec![255u8, 0, 0, 255].repeat(4 * 2); // 4x2 wide red
        let mut dst = vec![99u8; 4 * 4 * 4];
        blit_pixels_to_bgra(&src, 4, 2, false, &mut dst, 4, 4, ScaleMode::Fit);
        // Top row should be black bar (B=0,G=0,R=0,A=0 from fill(0))
        assert_eq!(&dst[0..4], &[0, 0, 0, 0]);
        // Middle row should be red in BGRA
        let mid = (2 * 4) * 4;
        assert_eq!(dst[mid], 0);
        assert_eq!(dst[mid + 1], 0);
        assert_eq!(dst[mid + 2], 255);
        assert_eq!(dst[mid + 3], 255);
    }
}

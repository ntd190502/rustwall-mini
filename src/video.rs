use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::{GUID, HSTRING, Interface};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_NV12,
    MFVideoFormat_RGB32, MFSTARTUP_FULL, MFSTARTUP_LITE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
};

static COM_INITIALIZED: AtomicBool = AtomicBool::new(false);
static MF_INITIALIZED: AtomicBool = AtomicBool::new(false);

pub fn init_mf() -> Result<(), String> {
    if !COM_INITIALIZED.load(Ordering::Acquire) {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            COM_INITIALIZED.store(true, Ordering::Release);
        } else {
            // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized on this thread.
            const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
            if hr.0 != RPC_E_CHANGED_MODE {
                return Err(format!("CoInitializeEx failed: 0x{:08X}", hr.0 as u32));
            }
        }
    }

    if !MF_INITIALIZED.load(Ordering::Acquire) {
        let res = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) };
        if res.is_err() {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
                .map_err(|e| format!("MFStartup failed: {e}"))?;
        }
        MF_INITIALIZED.store(true, Ordering::Release);
    }
    Ok(())
}

pub fn shutdown_mf() {
    if MF_INITIALIZED.swap(false, Ordering::AcqRel) {
        unsafe {
            let _ = MFShutdown();
        }
    }
    if COM_INITIALIZED.swap(false, Ordering::AcqRel) {
        unsafe {
            CoUninitialize();
        }
    }
}

pub enum VideoFrame<'a> {
    GpuTexture(&'a ID3D11Texture2D, u32),
    CpuBgra(&'a [u8]),
}

pub struct VideoMedia {
    reader: IMFSourceReader,
    pub width: usize,
    pub height: usize,
    default_stride: i32,
    native_delay_ms: u32,
    last_pts_100ns: Option<i64>,
    hw_mode: bool,
    // Keep sample alive so the DXVA texture stays valid until the next frame.
    current_sample: Option<IMFSample>,
    current_tex: Option<(ID3D11Texture2D, u32)>,
    canvas_bgra: Vec<u8>,
}

fn unpack_u64(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, (val & 0xFFFF_FFFF) as u32)
}

fn query_video_format(reader: &IMFSourceReader) -> Result<(usize, usize, i32, u32), String> {
    let mt: IMFMediaType = unsafe {
        reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .map_err(|e| format!("GetCurrentMediaType failed: {e}"))?
    };

    let packed_size = unsafe {
        mt.GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| format!("MF_MT_FRAME_SIZE failed: {e}"))?
    };
    let (w, h) = unpack_u64(packed_size);
    let width = w as usize;
    let height = h as usize;
    if width == 0 || height == 0 {
        return Err("invalid video dimensions (0x0)".to_string());
    }

    let default_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|v| v as i32)
        .unwrap_or((width * 4) as i32);

    let native_delay_ms = unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE) }
        .ok()
        .and_then(|packed| {
            let (num, den) = unpack_u64(packed);
            if num > 0 && den > 0 {
                let ms = (den as u64 * 1000) / num as u64;
                Some(ms.clamp(16, 200) as u32)
            } else {
                None
            }
        })
        .unwrap_or(33);

    Ok((width, height, default_stride, native_delay_ms))
}

fn open_hw_nv12(path: &Path, dxgi_manager: &IMFDXGIDeviceManager) -> Result<VideoMedia, String> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs, 2)
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
    }
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
    unsafe {
        attrs
            .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, dxgi_manager)
            .map_err(|e| format!("SetUnknown(D3D_MANAGER) failed: {e}"))?;
        attrs
            .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
            .map_err(|e| format!("SetUINT32(HW_TRANSFORMS) failed: {e}"))?;
    }

    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe {
        MFCreateSourceReaderFromURL(&url, &attrs)
            .map_err(|e| format!("MFCreateSourceReaderFromURL(HW) failed: {e}"))?
    };

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| format!("SetStreamSelection(VIDEO) failed: {e}"))?;

        let out_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(MAJOR_TYPE) failed: {e}"))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("SetGUID(NV12) failed: {e}"))?;

        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &out_type,
            )
            .map_err(|e| format!("SetCurrentMediaType(NV12) failed: {e}"))?;
    }

    let (width, height, default_stride, native_delay_ms) = query_video_format(&reader)?;

    Ok(VideoMedia {
        reader,
        width,
        height,
        default_stride,
        native_delay_ms,
        last_pts_100ns: None,
        hw_mode: true,
        current_sample: None,
        current_tex: None,
        canvas_bgra: Vec::new(),
    })
}

fn open_sw_rgb32(path: &Path) -> Result<VideoMedia, String> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs, 2)
            .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
    }
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
    unsafe {
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|e| format!("SetUINT32(VIDEO_PROCESSING) failed: {e}"))?;
    }

    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe {
        MFCreateSourceReaderFromURL(&url, &attrs)
            .map_err(|e| format!("MFCreateSourceReaderFromURL(SW) failed: {e}"))?
    };

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .map_err(|e| format!("SetStreamSelection(VIDEO) failed: {e}"))?;

        let out_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(MAJOR_TYPE) failed: {e}"))?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("SetGUID(RGB32) failed: {e}"))?;

        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &out_type,
            )
            .map_err(|e| format!("SetCurrentMediaType(RGB32) failed: {e}"))?;
    }

    let (width, height, default_stride, native_delay_ms) = query_video_format(&reader)?;
    let canvas_bgra = vec![0u8; width * height * 4];

    Ok(VideoMedia {
        reader,
        width,
        height,
        default_stride,
        native_delay_ms,
        last_pts_100ns: None,
        hw_mode: false,
        current_sample: None,
        current_tex: None,
        canvas_bgra,
    })
}

impl VideoMedia {
    pub fn open(path: &Path, dxgi_manager: Option<&IMFDXGIDeviceManager>) -> Result<Self, String> {
        init_mf()?;
        if let Some(mgr) = dxgi_manager {
            if let Ok(hw) = open_hw_nv12(path, mgr) {
                return Ok(hw);
            }
        }
        open_sw_rgb32(path)
    }

    pub fn is_hw_zero_copy(&self) -> bool {
        self.hw_mode
    }

    pub fn current_frame(&self) -> Option<VideoFrame<'_>> {
        if self.hw_mode {
            self.current_tex
                .as_ref()
                .map(|(tex, slice)| VideoFrame::GpuTexture(tex, *slice))
        } else if !self.canvas_bgra.is_empty() {
            Some(VideoFrame::CpuBgra(&self.canvas_bgra))
        } else {
            None
        }
    }

    /// Reads the next video frame, skipping intermediate frames when `min_step_ms` exceeds the
    /// video's native frame interval so playback stays real-time under low-FPS caps.
    pub fn next_frame(&mut self, min_step_ms: u32) -> Result<u32, String> {
        let target_pts = if min_step_ms > self.native_delay_ms {
            self.last_pts_100ns
                .map(|prev| prev + (min_step_ms as i64) * 10_000)
        } else {
            None
        };

        let mut did_loop = false;
        let mut skipped = 0u32;

        loop {
            let mut stream_flags: u32 = 0;
            let mut timestamp: i64 = 0;
            let mut sample = None;

            unsafe {
                self.reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut stream_flags),
                        Some(&mut timestamp),
                        Some(&mut sample),
                    )
                    .map_err(|e| format!("ReadSample failed: {e}"))?;
            }

            if (stream_flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
                let (w, h, stride, delay) = query_video_format(&self.reader)?;
                self.width = w;
                self.height = h;
                self.default_stride = stride;
                self.native_delay_ms = delay;
                if !self.hw_mode {
                    self.canvas_bgra.resize(w * h * 4, 0);
                }
            }

            if (stream_flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                if did_loop {
                    return Err("video stream ended immediately after loop seek".to_string());
                }
                did_loop = true;
                let zero = PROPVARIANT::from(0i64);
                unsafe {
                    self.reader
                        .SetCurrentPosition(&GUID::zeroed(), &zero)
                        .map_err(|e| format!("SetCurrentPosition(0) failed: {e}"))?;
                }
                self.last_pts_100ns = None;
                continue;
            }

            let Some(sample) = sample else {
                continue;
            };

            if let Some(target) = target_pts {
                if !did_loop && timestamp < target && skipped < 12 {
                    skipped += 1;
                    continue;
                }
            }

            if self.hw_mode {
                let buf: IMFMediaBuffer = unsafe {
                    sample
                        .GetBufferByIndex(0)
                        .map_err(|e| format!("GetBufferByIndex(0) failed: {e}"))?
                };
                let dxgi_buf: IMFDXGIBuffer = buf
                    .cast()
                    .map_err(|e| format!("cast IMFDXGIBuffer failed: {e}"))?;
                let mut tex_raw: *mut core::ffi::c_void = ptr::null_mut();
                unsafe {
                    dxgi_buf
                        .GetResource(&ID3D11Texture2D::IID, &mut tex_raw)
                        .map_err(|e| format!("IMFDXGIBuffer::GetResource failed: {e}"))?;
                }
                if tex_raw.is_null() {
                    return Err("IMFDXGIBuffer::GetResource returned null".to_string());
                }
                let tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(tex_raw) };
                let subresource = unsafe {
                    dxgi_buf
                        .GetSubresourceIndex()
                        .map_err(|e| format!("GetSubresourceIndex failed: {e}"))?
                };
                self.current_tex = Some((tex, subresource));
                self.current_sample = Some(sample);
            } else {
                let buf: IMFMediaBuffer = unsafe {
                    sample
                        .ConvertToContiguousBuffer()
                        .map_err(|e| format!("ConvertToContiguousBuffer failed: {e}"))?
                };
                copy_buffer_to_bgra(
                    &buf,
                    self.width,
                    self.height,
                    self.default_stride,
                    &mut self.canvas_bgra,
                )?;
            }

            self.last_pts_100ns = Some(timestamp);
            return Ok(self.native_delay_ms);
        }
    }
}

fn copy_buffer_to_bgra(
    buf: &IMFMediaBuffer,
    width: usize,
    height: usize,
    default_stride: i32,
    dst: &mut [u8],
) -> Result<(), String> {
    let row_bytes = width * 4;
    if dst.len() < row_bytes * height {
        return Err("video canvas buffer too small".to_string());
    }

    if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
        let mut scanline0: *mut u8 = ptr::null_mut();
        let mut pitch: i32 = 0;
        let lock_res = unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) };
        if lock_res.is_ok() && !scanline0.is_null() {
            for y in 0..height {
                let src_row = unsafe {
                    std::slice::from_raw_parts(
                        scanline0.offset(y as isize * pitch as isize),
                        row_bytes,
                    )
                };
                let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
                for px in dst_row.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
            unsafe {
                let _ = buf2d.Unlock2D();
            }
            return Ok(());
        }
    }

    let mut ptr_data: *mut u8 = ptr::null_mut();
    let mut cur_len: u32 = 0;
    unsafe {
        buf.Lock(&mut ptr_data, None, Some(&mut cur_len))
            .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
    }
    if ptr_data.is_null() {
        unsafe {
            let _ = buf.Unlock();
        }
        return Err("IMFMediaBuffer::Lock returned null".to_string());
    }

    let stride_abs = (default_stride.unsigned_abs() as usize).max(row_bytes);
    let min_needed = stride_abs.saturating_mul(height);
    if (cur_len as usize) < min_needed {
        unsafe {
            let _ = buf.Unlock();
        }
        return Err(format!(
            "locked video buffer too small: len={cur_len}, need={min_needed}"
        ));
    }

    for y in 0..height {
        let src_y = if default_stride >= 0 {
            y
        } else {
            height - 1 - y
        };
        let src_row =
            unsafe { std::slice::from_raw_parts(ptr_data.add(src_y * stride_abs), row_bytes) };
        let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        dst_row.copy_from_slice(src_row);
        for px in dst_row.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    unsafe {
        let _ = buf.Unlock();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use windows::Win32::Media::MediaFoundation::{
        IMFSinkWriter, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
        MFVideoFormat_H264, MF_MT_AVG_BITRATE, MF_MT_INTERLACE_MODE, MF_MT_PIXEL_ASPECT_RATIO,
    };

    fn pack_u64(hi: u32, lo: u32) -> u64 {
        ((hi as u64) << 32) | (lo as u64)
    }

    pub fn generate_test_mp4(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        total_frames: u32,
    ) -> Result<(), String> {
        init_mf()?;
        unsafe {
            let url = HSTRING::from(path.as_os_str());
            let writer: IMFSinkWriter = MFCreateSinkWriterFromURL(&url, None, None)
                .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {e}"))?;

            let out_mt: IMFMediaType = MFCreateMediaType()
                .map_err(|e| format!("out MFCreateMediaType failed: {e}"))?;
            out_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| e.to_string())?;
            out_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| e.to_string())?;
            out_mt
                .SetUINT32(&MF_MT_AVG_BITRATE, 400_000)
                .map_err(|e| e.to_string())?;
            out_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, 2)
                .map_err(|e| e.to_string())?;
            out_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| e.to_string())?;
            out_mt
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                .map_err(|e| e.to_string())?;
            out_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                .map_err(|e| e.to_string())?;

            let stream_idx = writer
                .AddStream(&out_mt)
                .map_err(|e| format!("AddStream failed: {e}"))?;

            let in_mt: IMFMediaType = MFCreateMediaType()
                .map_err(|e| format!("in MFCreateMediaType failed: {e}"))?;
            in_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| e.to_string())?;
            in_mt
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                .map_err(|e| e.to_string())?;
            in_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, 2)
                .map_err(|e| e.to_string())?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| e.to_string())?;
            in_mt
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                .map_err(|e| e.to_string())?;
            in_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                .map_err(|e| e.to_string())?;

            writer
                .SetInputMediaType(stream_idx, &in_mt, None)
                .map_err(|e| format!("SetInputMediaType failed: {e}"))?;
            writer
                .BeginWriting()
                .map_err(|e| format!("BeginWriting failed: {e}"))?;

            let frame_bytes = (width * height * 4) as usize;
            let dur_100ns = 10_000_000i64 / fps as i64;

            for i in 0..total_frames {
                let buf: IMFMediaBuffer = MFCreateMemoryBuffer(frame_bytes as u32)
                    .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?;
                let mut data_ptr: *mut u8 = ptr::null_mut();
                buf.Lock(&mut data_ptr, None, None)
                    .map_err(|e| e.to_string())?;
                let slice = std::slice::from_raw_parts_mut(data_ptr, frame_bytes);
                let (b, g, r) = if i < total_frames / 2 {
                    (220u8, 60u8, 30u8)
                } else {
                    (30u8, 120u8, 220u8)
                };
                for px in slice.chunks_exact_mut(4) {
                    px[0] = b;
                    px[1] = g;
                    px[2] = r;
                    px[3] = 255;
                }
                buf.Unlock().map_err(|e| e.to_string())?;
                buf.SetCurrentLength(frame_bytes as u32)
                    .map_err(|e| e.to_string())?;

                let sample: IMFSample = MFCreateSample().map_err(|e| e.to_string())?;
                sample.AddBuffer(&buf).map_err(|e| e.to_string())?;
                sample
                    .SetSampleTime(i as i64 * dur_100ns)
                    .map_err(|e| e.to_string())?;
                sample
                    .SetSampleDuration(dur_100ns)
                    .map_err(|e| e.to_string())?;
                writer
                    .WriteSample(stream_idx, &sample)
                    .map_err(|e| e.to_string())?;
            }

            writer
                .Finalize()
                .map_err(|e| format!("Finalize failed: {e}"))?;
        }
        Ok(())
    }

    #[test]
    fn mp4_roundtrip_skip_and_loop() {
        let tmp: PathBuf = std::env::temp_dir().join("rustwall_mini_unit_test.mp4");
        let _ = fs::remove_file(&tmp);

        generate_test_mp4(&tmp, 64, 64, 30, 30).expect("generate test mp4");

        let mut video = VideoMedia::open(&tmp, None).expect("open test mp4");
        assert_eq!(video.width, 64);
        assert_eq!(video.height, 64);
        assert!(!video.is_hw_zero_copy());

        let mut saw_non_black = false;
        for _ in 0..15 {
            let delay = video.next_frame(100).expect("read frame");
            assert!(delay >= 16);
            if let Some(VideoFrame::CpuBgra(px)) = video.current_frame() {
                if px[0] > 20 || px[1] > 20 || px[2] > 20 {
                    saw_non_black = true;
                }
            }
        }
        assert!(saw_non_black, "decoded MP4 frame should contain visible color");

        drop(video);
        let _ = fs::remove_file(&tmp);
    }
}

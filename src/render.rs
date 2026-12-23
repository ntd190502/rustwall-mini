use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;

use windows::core::{GUID, Interface, PCSTR};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, MFCreateDXGIDeviceManager,
};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::config::ScaleMode;

struct CachedVideoProcessor {
    vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

struct CachedUploadTex {
    tex: ID3D11Texture2D,
    width: u32,
    height: u32,
}

pub struct D3dPresenter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dxgi_manager: Option<IMFDXGIDeviceManager>,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_visual: IDCompositionVisual,
    swap_chain: IDXGISwapChain1,
    vp_cache: Option<CachedVideoProcessor>,
    upload_tex: Option<CachedUploadTex>,
    swizzle_buf: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

fn dcomp_create_device(dxgi_device: &IDXGIDevice) -> Result<IDCompositionDevice, String> {
    type CreateDevFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32;

    let dll_name: Vec<u16> = "dcomp.dll\0".encode_utf16().collect();
    let module = unsafe { LoadLibraryW(dll_name.as_ptr()) };
    if module.is_null() {
        return Err("LoadLibraryW(dcomp.dll) failed".to_string());
    }
    let proc = unsafe { GetProcAddress(module, b"DCompositionCreateDevice\0".as_ptr()) };
    let Some(func_ptr) = proc else {
        return Err("GetProcAddress(DCompositionCreateDevice) failed".to_string());
    };
    let func: CreateDevFn = unsafe { std::mem::transmute(func_ptr) };

    let mut out: *mut c_void = ptr::null_mut();
    let hr = unsafe { func(dxgi_device.as_raw(), &IDCompositionDevice::IID, &mut out) };
    if hr != 0 || out.is_null() {
        return Err(format!("DCompositionCreateDevice failed: hr=0x{:08X}", hr as u32));
    }
    let _ = HMODULE(module);
    let _ = PCSTR::null();
    Ok(unsafe { IDCompositionDevice::from_raw(out) })
}

impl D3dPresenter {
    pub fn new(wallpaper_hwnd: *mut c_void, width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);

        let feature_levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
        ];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut chosen_level = D3D_FEATURE_LEVEL(0);

        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE(ptr::null_mut()),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut chosen_level),
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
        }
        let device = device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
        let context = context.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;

        // Mandatory for Media Foundation DXVA shared access on this D3D11 device.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| format!("cast ID3D11VideoDevice failed: {e}"))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|e| format!("cast ID3D11VideoContext failed: {e}"))?;

        // Create IMFDXGIDeviceManager for zero-copy hardware H.264/HEVC decoding.
        let dxgi_manager = unsafe {
            let mut reset_token: u32 = 0;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            if MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr).is_ok() {
                if let Some(ref m) = mgr {
                    if m.ResetDevice(&device, reset_token).is_ok() {
                        mgr
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("cast IDXGIDevice failed: {e}"))?;
        let adapter: IDXGIAdapter = unsafe {
            dxgi_device
                .GetAdapter()
                .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?
        };
        let factory2: IDXGIFactory2 = unsafe {
            adapter
                .GetParent()
                .map_err(|e| format!("IDXGIAdapter::GetParent(IDXGIFactory2) failed: {e}"))?
        };

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let swap_chain: IDXGISwapChain1 = unsafe {
            factory2
                .CreateSwapChainForComposition(&device, &desc, None)
                .map_err(|e| format!("CreateSwapChainForComposition failed: {e}"))?
        };

        let dcomp_device = dcomp_create_device(&dxgi_device)?;
        let dcomp_target = unsafe {
            dcomp_device
                .CreateTargetForHwnd(HWND(wallpaper_hwnd), true)
                .map_err(|e| format!("CreateTargetForHwnd failed: {e}"))?
        };
        let dcomp_visual = unsafe {
            dcomp_device
                .CreateVisual()
                .map_err(|e| format!("CreateVisual failed: {e}"))?
        };
        unsafe {
            dcomp_visual
                .SetContent(&swap_chain)
                .map_err(|e| format!("IDCompositionVisual::SetContent failed: {e}"))?;
            dcomp_target
                .SetRoot(&dcomp_visual)
                .map_err(|e| format!("IDCompositionTarget::SetRoot failed: {e}"))?;
            dcomp_device
                .Commit()
                .map_err(|e| format!("IDCompositionDevice::Commit failed: {e}"))?;
        }

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            dxgi_manager,
            dcomp_device,
            _dcomp_target: dcomp_target,
            _dcomp_visual: dcomp_visual,
            swap_chain,
            vp_cache: None,
            upload_tex: None,
            swizzle_buf: Vec::new(),
            width: w,
            height: h,
        })
    }

    pub fn dxgi_manager(&self) -> Option<&IMFDXGIDeviceManager> {
        self.dxgi_manager.as_ref()
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        let w = width.max(1);
        let h = height.max(1);
        if self.width == w && self.height == h {
            return Ok(());
        }
        self.vp_cache = None;
        unsafe {
            self.swap_chain
                .ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                .map_err(|e| format!("ResizeBuffers failed: {e}"))?;
            self.dcomp_device
                .Commit()
                .map_err(|e| format!("Commit after resize failed: {e}"))?;
        }
        self.width = w;
        self.height = h;
        Ok(())
    }

    fn ensure_video_processor(
        &mut self,
        src_w: u32,
        src_h: u32,
    ) -> Result<(&ID3D11VideoProcessorEnumerator, &ID3D11VideoProcessor), String> {
        let needs_new = match self.vp_cache.as_ref() {
            Some(c) => {
                c.src_w != src_w
                    || c.src_h != src_h
                    || c.dst_w != self.width
                    || c.dst_h != self.height
            }
            None => true,
        };
        if needs_new {
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 30,
                    Denominator: 1,
                },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 30,
                    Denominator: 1,
                },
                OutputWidth: self.width,
                OutputHeight: self.height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let vp_enum = unsafe {
                self.video_device
                    .CreateVideoProcessorEnumerator(&content_desc)
                    .map_err(|e| format!("CreateVideoProcessorEnumerator failed: {e}"))?
            };
            let vp = unsafe {
                self.video_device
                    .CreateVideoProcessor(&vp_enum, 0)
                    .map_err(|e| format!("CreateVideoProcessor failed: {e}"))?
            };
            self.vp_cache = Some(CachedVideoProcessor {
                vp_enum,
                vp,
                src_w,
                src_h,
                dst_w: self.width,
                dst_h: self.height,
            });
        }
        let c = self.vp_cache.as_ref().unwrap();
        Ok((&c.vp_enum, &c.vp))
    }

    pub fn present_texture(
        &mut self,
        src_tex: &ID3D11Texture2D,
        array_slice: u32,
        src_w: u32,
        src_h: u32,
        scale: ScaleMode,
    ) -> Result<(), String> {
        let dst_w = self.width;
        let dst_h = self.height;
        let (src_rect, dst_rect) = compute_rects(src_w, src_h, dst_w, dst_h, scale);
        let full_dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };

        let (vp_enum, vp) = self.ensure_video_processor(src_w.max(1), src_h.max(1))?;
        let vp_enum = vp_enum.clone();
        let vp = vp.clone();

        unsafe {
            let backbuffer: ID3D11Texture2D = self
                .swap_chain
                .GetBuffer(0)
                .map_err(|e| format!("GetBuffer(0) failed: {e}"))?;

            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
            self.video_device
                .CreateVideoProcessorOutputView(&backbuffer, &vp_enum, &out_desc, Some(&mut out_view))
                .map_err(|e| format!("CreateVideoProcessorOutputView failed: {e}"))?;
            let out_view = out_view.ok_or_else(|| "null VideoProcessorOutputView".to_string())?;

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: array_slice,
                    },
                },
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            self.video_device
                .CreateVideoProcessorInputView(src_tex, &vp_enum, &in_desc, Some(&mut in_view))
                .map_err(|e| format!("CreateVideoProcessorInputView failed: {e}"))?;

            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            self.video_context
                .VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
            self.video_context
                .VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&vp, true, Some(&full_dst_rect));

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(in_view),
                ..Default::default()
            };

            let blt_res = self
                .video_context
                .VideoProcessorBlt(&vp, &out_view, 0, &[stream.clone()]);

            // Always release the input view refcount to avoid stalling DXVA texture pools.
            drop(ManuallyDrop::take(&mut stream.pInputSurface));

            blt_res.map_err(|e| format!("VideoProcessorBlt failed: {e}"))?;

            let hr = self.swap_chain.Present(0, DXGI_PRESENT(0));
            if hr.is_err() {
                return Err(format!("SwapChain::Present failed: 0x{:08X}", hr.0 as u32));
            }
        }
        Ok(())
    }

    pub fn present_cpu_rgba_or_bgra(
        &mut self,
        pixels: &[u8],
        src_w: u32,
        src_h: u32,
        is_bgra: bool,
        scale: ScaleMode,
    ) -> Result<(), String> {
        let row_bytes = (src_w as usize) * 4;
        let needed = row_bytes * (src_h as usize);
        if pixels.len() < needed || src_w == 0 || src_h == 0 {
            return Ok(());
        }

        let need_tex = match self.upload_tex.as_ref() {
            Some(c) => c.width != src_w || c.height != src_h,
            None => true,
        };
        if need_tex {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: src_w,
                Height: src_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D(upload) failed: {e}"))?;
            }
            let tex = tex.ok_or_else(|| "null upload texture".to_string())?;
            self.upload_tex = Some(CachedUploadTex {
                tex,
                width: src_w,
                height: src_h,
            });
        }

        let upload_ptr = if is_bgra {
            pixels.as_ptr()
        } else {
            if self.swizzle_buf.len() != needed {
                self.swizzle_buf.resize(needed, 0);
            }
            for (dst, src) in self
                .swizzle_buf
                .chunks_exact_mut(4)
                .zip(pixels[..needed].chunks_exact(4))
            {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            }
            self.swizzle_buf.as_ptr()
        };

        let tex = self.upload_tex.as_ref().unwrap().tex.clone();
        unsafe {
            self.context.UpdateSubresource(
                &tex,
                0,
                None,
                upload_ptr as *const c_void,
                row_bytes as u32,
                0,
            );
        }

        self.present_texture(&tex, 0, src_w, src_h, scale)
    }
}

pub fn compute_rects(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    scale: ScaleMode,
) -> (RECT, RECT) {
    let sw = src_w.max(1) as f64;
    let sh = src_h.max(1) as f64;
    let dw = dst_w.max(1) as f64;
    let dh = dst_h.max(1) as f64;
    let src_ratio = sw / sh;
    let dst_ratio = dw / dh;

    match scale {
        ScaleMode::Fill => {
            let src_rect = if src_ratio > dst_ratio {
                let crop_w = (sh * dst_ratio).round().clamp(1.0, sw) as i32;
                let x0 = ((src_w as i32) - crop_w) / 2;
                RECT {
                    left: x0,
                    top: 0,
                    right: x0 + crop_w,
                    bottom: src_h as i32,
                }
            } else {
                let crop_h = (sw / dst_ratio).round().clamp(1.0, sh) as i32;
                let y0 = ((src_h as i32) - crop_h) / 2;
                RECT {
                    left: 0,
                    top: y0,
                    right: src_w as i32,
                    bottom: y0 + crop_h,
                }
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_w as i32,
                bottom: dst_h as i32,
            };
            (src_rect, dst_rect)
        }
        ScaleMode::Fit => {
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst_rect = if src_ratio > dst_ratio {
                let fit_h = (dw / src_ratio).round().clamp(1.0, dh) as i32;
                let y0 = ((dst_h as i32) - fit_h) / 2;
                RECT {
                    left: 0,
                    top: y0,
                    right: dst_w as i32,
                    bottom: y0 + fit_h,
                }
            } else {
                let fit_w = (dh * src_ratio).round().clamp(1.0, dw) as i32;
                let x0 = ((dst_w as i32) - fit_w) / 2;
                RECT {
                    left: x0,
                    top: 0,
                    right: x0 + fit_w,
                    bottom: dst_h as i32,
                }
            };
            (src_rect, dst_rect)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_rects_fit_letterboxes_correctly() {
        let (src, dst) = compute_rects(1920, 1080, 1920, 1920, ScaleMode::Fit);
        assert_eq!((src.left, src.top, src.right, src.bottom), (0, 0, 1920, 1080));
        assert_eq!(dst.left, 0);
        assert_eq!(dst.right, 1920);
        assert!(dst.top > 0 && dst.bottom < 1920);
    }

    #[test]
    fn compute_rects_fill_crops_correctly() {
        let (src, dst) = compute_rects(1920, 1080, 1080, 1080, ScaleMode::Fill);
        assert_eq!((dst.left, dst.top, dst.right, dst.bottom), (0, 0, 1080, 1080));
        assert!(src.left > 0 && src.right < 1920);
        assert_eq!(src.bottom - src.top, 1080);
    }
}

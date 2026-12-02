//! D3D11 device + GPU-side BGRA -> NV12 conversion/scaling (zero-copy, regra 1 do PRD).

use anyhow::{Context, Result, bail};
use std::sync::Arc;
use windows::Win32::Foundation::{HMODULE, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

/// COM pointers are moved between our threads; the device is multithread-protected.
pub(crate) struct SendCom<T>(pub(crate) T);
unsafe impl<T> Send for SendCom<T> {}
unsafe impl<T> Sync for SendCom<T> {}

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

// The device is free-threaded and the immediate context is multithread-protected (see new()).
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    pub fn new() -> Result<Self> {
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
        }
        let device: ID3D11Device = device.unwrap();
        let context: ID3D11DeviceContext = context.unwrap();
        // WGC callback thread, the converter and the MF encoder all touch the immediate context.
        let mt: ID3D11Multithread = context.cast()?;
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok(Self { device, context })
    }
}

/// Scales + converts captured BGRA textures into a ring of NV12 textures for the encoder.
pub struct Converter {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumr: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    /// Small flat cache for WGC's 2-3 recycled input textures (faster than HashMap, zero hashing).
    in_views: Vec<(usize, ID3D11VideoProcessorInputView)>,
    ring: Vec<(Arc<SendCom<ID3D11Texture2D>>, ID3D11VideoProcessorOutputView)>,
    next: usize,
    pub in_w: u32,
    pub in_h: u32,
}

/// Pool of NV12 textures; slots are only reused once `Arc::strong_count == 1` (neither the
/// encoder queue, the in-flight MFT, nor the heartbeat still references it).
const RING: usize = 12;

impl Converter {
    pub fn new(gpu: &Gpu, in_w: u32, in_h: u32, out_w: u32, out_h: u32, fps: u32) -> Result<Self> {
        if in_w == 0 || in_h == 0 || out_w == 0 || out_h == 0 {
            bail!("dimensões inválidas ({in_w}×{in_h} -> {out_w}×{out_h})");
        }
        let fps = fps.max(1);
        let vdev: ID3D11VideoDevice = gpu.device.cast().context("ID3D11VideoDevice")?;
        let vctx: ID3D11VideoContext = gpu.context.cast().context("ID3D11VideoContext")?;
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumr = vdev.CreateVideoProcessorEnumerator(&desc)?;
            let vp = vdev.CreateVideoProcessor(&enumr, 0)?;
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // input: RGB full range; output: BT.709 limited range (what browsers assume for HD).
            let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &input_cs);
            vctx.VideoProcessorSetOutputColorSpace(&vp, &output_cs);

            // Letterbox: keep the source aspect ratio inside the output frame (even-aligned for NV12).
            let scale = f64::min(out_w as f64 / in_w as f64, out_h as f64 / in_h as f64);
            let dw = (((in_w as f64 * scale) as i32) & !1).max(2).min(out_w as i32);
            let dh = (((in_h as f64 * scale) as i32) & !1).max(2).min(out_h as i32);
            let (dx, dy) = (((out_w as i32 - dw) / 2) & !1, ((out_h as i32 - dh) / 2) & !1);
            let src = RECT {
                left: 0,
                top: 0,
                right: in_w as i32,
                bottom: in_h as i32,
            };
            let dst = RECT {
                left: dx,
                top: dy,
                right: dx + dw,
                bottom: dy + dh,
            };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));

            let mut ring = Vec::with_capacity(RING);
            for _ in 0..RING {
                let tex = create_nv12(&gpu.device, out_w, out_h)?;
                let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut ov = None;
                vdev.CreateVideoProcessorOutputView(&tex, &enumr, &ov_desc, Some(&mut ov))?;
                ring.push((Arc::new(SendCom(tex)), ov.unwrap()));
            }
            Ok(Self {
                vdev,
                vctx,
                enumr,
                vp,
                in_views: Vec::with_capacity(8),
                ring,
                next: 0,
                in_w,
                in_h,
            })
        }
    }

    /// GPU blit + convert into an idle ring slot. Returns `Ok(None)` if every slot is still in use
    /// by the encoder/heartbeat (never overwrites an in-flight texture).
    pub(crate) fn convert(
        &mut self,
        src: &ID3D11Texture2D,
    ) -> Result<Option<Arc<SendCom<ID3D11Texture2D>>>> {
        let Some(slot) = (0..self.ring.len())
            .map(|k| (self.next + k) % self.ring.len())
            .find(|&idx| Arc::strong_count(&self.ring[idx].0) == 1)
        else {
            return Ok(None);
        };
        let key = src.as_raw() as usize;
        let iv = if let Some((_, iv)) = self.in_views.iter().find(|(k, _)| *k == key) {
            iv.clone()
        } else {
            // WGC recycles 2-3 textures; anything more means the pool was recreated.
            if self.in_views.len() >= 8 {
                self.in_views.clear();
            }
            let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut iv = None;
            unsafe {
                self.vdev.CreateVideoProcessorInputView(
                    src,
                    &self.enumr,
                    &iv_desc,
                    Some(&mut iv),
                )?;
            }
            let iv = iv.unwrap();
            self.in_views.push((key, iv.clone()));
            iv
        };
        let (tex, ov) = &self.ring[slot];
        self.next = (slot + 1) % self.ring.len();
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: std::mem::ManuallyDrop::new(Some(iv)),
            ..Default::default()
        };
        let streams = [stream];
        let r = unsafe { self.vctx.VideoProcessorBlt(&self.vp, ov, 0, &streams) };
        let [s] = streams;
        drop(std::mem::ManuallyDrop::into_inner(s.pInputSurface));
        r?;
        Ok(Some(tex.clone()))
    }
}

fn create_nv12(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe {
        if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
            // Some drivers reject BIND_VIDEO_ENCODER on NV12; render target alone also works with MF.
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            device.CreateTexture2D(&desc, None, Some(&mut tex))?;
        }
    }
    Ok(tex.unwrap())
}

/// Output size for a target height, keeping the source aspect, rounded to even numbers (>= 2).
pub fn fit_size(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || target_h == 0 {
        return (2, 2);
    }
    let h = target_h.min(src_h).max(2);
    let w = ((src_w as u64 * h as u64) / src_h as u64) as u32;
    ((w & !1).max(2), (h & !1).max(2))
}

#[cfg(test)]
mod tests {
    #[test]
    fn fit() {
        assert_eq!(super::fit_size(2560, 1440, 1080), (1920, 1080));
        assert_eq!(super::fit_size(1920, 1080, 1440), (1920, 1080));
        assert_eq!(super::fit_size(3440, 1440, 720), (1720, 720));
        assert_eq!(super::fit_size(1001, 563, 720), (1000, 562));
    }
}

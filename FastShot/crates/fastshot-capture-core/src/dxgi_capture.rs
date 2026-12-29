//! Native DXGI Desktop Duplication backend supporting:
//! - D3D11 feature levels 11_0, 10_1, and 10_0
//! - Adapter-matched device creation (hybrid-GPU laptops)
//! - Multi-monitor coordinates (including negative origins)
//! - Display rotation metadata (90/180/270 degrees)
//! - HDR scRGB (`R16G16B16A16_FLOAT`) tone-mapping to sRGB BGRA8
//! - Automatic `DXGI_ERROR_ACCESS_LOST` handling
use crate::logger::{log_error, log_info};
use crate::Rect;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_ROTATION,
    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;

pub const DXGI_ERROR_WAIT_TIMEOUT_HR: i32 = 0x887A0027u32 as i32;
pub const DXGI_ERROR_ACCESS_LOST_HR: i32 = 0x887A0026u32 as i32;

#[derive(Clone, Debug, Serialize)]
pub struct AdapterInfo {
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_vram_mb: u64,
    pub feature_level: String,
    pub outputs: Vec<String>,
}

pub struct DxgiCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    staging_hdr: bool,
    pub feature_level: D3D_FEATURE_LEVEL,
    pub adapter_name: String,
    pub rect: Rect,
    pub rotation: DXGI_MODE_ROTATION,
    pub is_hdr: bool,
}

unsafe impl Send for DxgiCapture {}

pub enum DxgiFrameStatus {
    NewFrame,
    Timeout,
    PointerOnly,
    AccessLost,
}

pub fn feature_level_name(fl: D3D_FEATURE_LEVEL) -> &'static str {
    if fl == D3D_FEATURE_LEVEL_11_0 {
        "11_0"
    } else if fl == D3D_FEATURE_LEVEL_10_1 {
        "10_1"
    } else if fl == D3D_FEATURE_LEVEL_10_0 {
        "10_0"
    } else {
        "other"
    }
}

fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Enumerate all DXGI adapters and test D3D11 feature level support on each.
pub fn probe_adapters() -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let levels = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            let desc = adapter.GetDesc1().unwrap_or_default();
            let mut outputs = Vec::new();
            let mut oi = 0u32;
            while let Ok(o) = adapter.EnumOutputs(oi) {
                if let Ok(od) = o.GetDesc() {
                    if od.AttachedToDesktop.as_bool() {
                        outputs.push(format!(
                            "{} ({},{} {}x{})",
                            wide_to_string(&od.DeviceName),
                            od.DesktopCoordinates.left,
                            od.DesktopCoordinates.top,
                            od.DesktopCoordinates.right - od.DesktopCoordinates.left,
                            od.DesktopCoordinates.bottom - od.DesktopCoordinates.top
                        ));
                    }
                }
                oi += 1;
            }
            let mut fl = D3D_FEATURE_LEVEL_10_0;
            let fl_str = match D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                None,
                Some(&mut fl),
                None,
            ) {
                Ok(()) => feature_level_name(fl).to_string(),
                Err(e) => format!("unavailable (0x{:08X})", e.code().0 as u32),
            };
            out.push(AdapterInfo {
                index: idx,
                name: wide_to_string(&desc.Description),
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_vram_mb: (desc.DedicatedVideoMemory / (1024 * 1024)) as u64,
                feature_level: fl_str,
                outputs,
            });
            idx += 1;
        }
    }
    out
}

impl DxgiCapture {
    /// Open DXGI Desktop Duplication on the specific adapter that owns `target`.
    pub fn open_for_rect(target: Rect) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| {
                log_error(&format!(
                    "CreateDXGIFactory1 failed: hr=0x{:08X} {e}",
                    e.code().0 as u32
                ));
                e
            })?;

            // Find the adapter + output owning `target` (essential for hybrid-GPU laptops).
            let mut chosen: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC, String)> = None;
            let mut fallback: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC, String)> =
                None;
            let mut ai = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                let adapter_name = adapter
                    .GetDesc1()
                    .map(|d| wide_to_string(&d.Description))
                    .unwrap_or_else(|_| format!("Adapter {ai}"));
                let mut oi = 0u32;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    if let Ok(od) = output.GetDesc() {
                        if od.AttachedToDesktop.as_bool() {
                            let r = Rect {
                                x: od.DesktopCoordinates.left,
                                y: od.DesktopCoordinates.top,
                                width: (od.DesktopCoordinates.right - od.DesktopCoordinates.left)
                                    .max(0) as u32,
                                height: (od.DesktopCoordinates.bottom - od.DesktopCoordinates.top)
                                    .max(0) as u32,
                            };
                            if let Ok(o1) = output.cast::<IDXGIOutput1>() {
                                if r == target {
                                    chosen = Some((adapter.clone(), o1, od, adapter_name.clone()));
                                    break;
                                }
                                if fallback.is_none() {
                                    fallback =
                                        Some((adapter.clone(), o1, od, adapter_name.clone()));
                                }
                            }
                        }
                    }
                    oi += 1;
                }
                if chosen.is_some() {
                    break;
                }
                ai += 1;
            }

            let (adapter, output1, od, adapter_name) =
                chosen.or(fallback).context("No attached DXGI output found")?;

            let levels = [
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut fl = D3D_FEATURE_LEVEL_10_0;

            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut fl),
                Some(&mut context),
            )
            .map_err(|e| {
                log_error(&format!(
                    "D3D11CreateDevice on '{adapter_name}' failed: hr=0x{:08X} {e}",
                    e.code().0 as u32
                ));
                e
            })?;

            let device = device.context("D3D11CreateDevice returned null device")?;
            let context = context.context("D3D11CreateDevice returned null context")?;

            let duplication = output1.DuplicateOutput(&device).map_err(|e| {
                log_error(&format!(
                    "IDXGIOutput1::DuplicateOutput on '{adapter_name}' failed: hr=0x{:08X} {e}",
                    e.code().0 as u32
                ));
                e
            })?;

            let rect = Rect {
                x: od.DesktopCoordinates.left,
                y: od.DesktopCoordinates.top,
                width: (od.DesktopCoordinates.right - od.DesktopCoordinates.left).max(0) as u32,
                height: (od.DesktopCoordinates.bottom - od.DesktopCoordinates.top).max(0) as u32,
            };

            log_info(&format!(
                "DXGI Duplication opened: adapter='{adapter_name}', FL={}, rot={}, rect=({},{}) {}x{}",
                feature_level_name(fl),
                od.Rotation.0,
                rect.x,
                rect.y,
                rect.width,
                rect.height
            ));

            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                staging_w: 0,
                staging_h: 0,
                staging_hdr: false,
                feature_level: fl,
                adapter_name,
                rect,
                rotation: od.Rotation,
                is_hdr: false,
            })
        }
    }

    fn ensure_staging(&mut self, w: u32, h: u32, is_hdr: bool) -> Result<&ID3D11Texture2D> {
        if self.staging.is_some()
            && self.staging_w == w
            && self.staging_h == h
            && self.staging_hdr == is_hdr
        {
            return Ok(self.staging.as_ref().unwrap());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: if is_hdr {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .context("CreateTexture2D staging failed")?;
        }
        self.staging = Some(tex.context("CreateTexture2D returned null")?);
        self.staging_w = w;
        self.staging_h = h;
        self.staging_hdr = is_hdr;
        Ok(self.staging.as_ref().unwrap())
    }

    /// Acquire the next desktop frame and copy tightly-packed upright BGRA8 into `dst`.
    /// Automatically tone-maps HDR `R16G16B16A16_FLOAT` frames and un-rotates rotated displays.
    pub fn acquire_bgra(&mut self, timeout_ms: u32, dst: &mut Vec<u8>) -> Result<DxgiFrameStatus> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let hr = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        };
        if let Err(e) = hr {
            let code = e.code().0;
            if code == DXGI_ERROR_WAIT_TIMEOUT_HR {
                return Ok(DxgiFrameStatus::Timeout);
            }
            if code == DXGI_ERROR_ACCESS_LOST_HR {
                log_info("DXGI_ERROR_ACCESS_LOST — will recreate duplication");
                return Ok(DxgiFrameStatus::AccessLost);
            }
            log_error(&format!(
                "AcquireNextFrame failed: hr=0x{:08X} {e}",
                code as u32
            ));
            return Err(e.into());
        }

        struct ReleaseGuard(IDXGIOutputDuplication);
        impl Drop for ReleaseGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = self.0.ReleaseFrame();
                }
            }
        }
        let _guard = ReleaseGuard(self.duplication.clone());

        if info.LastPresentTime == 0 {
            return Ok(DxgiFrameStatus::PointerOnly);
        }

        let Some(res) = resource else {
            return Ok(DxgiFrameStatus::Timeout);
        };
        let tex: ID3D11Texture2D = res.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let is_hdr = match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM => false,
            DXGI_FORMAT_R16G16B16A16_FLOAT => true,
            other => bail!("Unsupported DXGI format: {}", other.0),
        };
        self.is_hdr = is_hdr;

        let w = desc.Width as usize;
        let h = desc.Height as usize;
        let staging = self.ensure_staging(desc.Width, desc.Height, is_hdr)?.clone();
        unsafe {
            self.context.CopyResource(&staging, &tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map failed")?;
            let src_ptr = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;

            let row_bytes = w * 4;
            let total = row_bytes * h;
            dst.resize(total, 0);

            if !is_hdr {
                for y in 0..h {
                    let s = std::slice::from_raw_parts(src_ptr.add(y * pitch), row_bytes);
                    dst[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(s);
                }
                for px in dst.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            } else {
                // scRGB float16 (linear, 1.0 == 80 nits) -> Reinhard-clamped sRGB BGRA8.
                for y in 0..h {
                    let row = std::slice::from_raw_parts(src_ptr.add(y * pitch).cast::<u16>(), w * 4);
                    let out_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
                    for x in 0..w {
                        let r = scrgb_to_srgb_u8(f16_to_f32(row[x * 4]));
                        let g = scrgb_to_srgb_u8(f16_to_f32(row[x * 4 + 1]));
                        let b = scrgb_to_srgb_u8(f16_to_f32(row[x * 4 + 2]));
                        out_row[x * 4] = b;
                        out_row[x * 4 + 1] = g;
                        out_row[x * 4 + 2] = r;
                        out_row[x * 4 + 3] = 255;
                    }
                }
            }
            self.context.Unmap(&staging, 0);
        }

        // Handle rotated outputs so returned buffer always matches desktop orientation.
        let (out_w, out_h) = unrotate_bgra_if_needed(dst, w, h, self.rotation);
        self.rect.width = out_w as u32;
        self.rect.height = out_h as u32;
        Ok(DxgiFrameStatus::NewFrame)
    }
}

/// Convert IEEE 754 binary16 (half float) to f32 without external crates.
#[inline]
fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h >> 15) as u32) << 31;
    let exp = ((h >> 10) & 0x1F) as u32;
    let mant = (h & 0x3FF) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 1i32 - 15 + 127;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3FF;
            sign | ((e as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7F80_0000 | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

/// Simple SDR-safe tone-map from linear scRGB (1.0 = 80 nits, 2.5 ~ 200 nits SDR white).
#[inline]
fn scrgb_to_srgb_u8(v: f32) -> u8 {
    let c = (v / 2.5).max(0.0);
    let tm = c / (1.0 + c) * 1.35; // gentle highlight roll-off
    let x = tm.clamp(0.0, 1.0);
    let srgb = if x <= 0.003_130_8 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    };
    (srgb.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn unrotate_bgra_if_needed(
    buf: &mut Vec<u8>,
    w: usize,
    h: usize,
    rot: DXGI_MODE_ROTATION,
) -> (usize, usize) {
    if rot == DXGI_MODE_ROTATION_ROTATE90 {
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let s = (y * w + x) * 4;
                let nx = y;
                let ny = w - 1 - x;
                let d = (ny * h + nx) * 4;
                out[d..d + 4].copy_from_slice(&buf[s..s + 4]);
            }
        }
        *buf = out;
        (h, w)
    } else if rot == DXGI_MODE_ROTATION_ROTATE180 {
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let s = (y * w + x) * 4;
                let d = ((h - 1 - y) * w + (w - 1 - x)) * 4;
                out[d..d + 4].copy_from_slice(&buf[s..s + 4]);
            }
        }
        *buf = out;
        (w, h)
    } else if rot == DXGI_MODE_ROTATION_ROTATE270 {
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let s = (y * w + x) * 4;
                let nx = h - 1 - y;
                let ny = x;
                let d = (ny * h + nx) * 4;
                out[d..d + 4].copy_from_slice(&buf[s..s + 4]);
            }
        }
        *buf = out;
        (h, w)
    } else {
        (w, h)
    }
}

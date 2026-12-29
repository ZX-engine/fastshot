//! Preallocated GDI BitBlt capture backend with optional cursor compositing.
use crate::Rect;
use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, ICONINFO,
};

pub struct GdiSurface {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

unsafe impl Send for GdiSurface {}

impl Default for GdiSurface {
    fn default() -> Self {
        Self {
            screen: HDC::default(),
            memory: HDC::default(),
            bitmap: HBITMAP::default(),
            previous: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            width: 0,
            height: 0,
        }
    }
}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        self.release();
    }
}

impl GdiSurface {
    fn release(&mut self) {
        unsafe {
            if !self.previous.0.is_null() {
                let _ = SelectObject(self.memory, self.previous);
                self.previous = HGDIOBJ::default();
            }
            if !self.bitmap.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                self.bitmap = HBITMAP::default();
            }
            if !self.memory.0.is_null() {
                let _ = DeleteDC(self.memory);
                self.memory = HDC::default();
            }
            if !self.screen.0.is_null() {
                let _ = ReleaseDC(None, self.screen);
                self.screen = HDC::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.width = 0;
        self.height = 0;
    }

    fn ensure(&mut self, width: i32, height: i32) -> Result<()> {
        if self.width == width && self.height == height && !self.bits.is_null() {
            return Ok(());
        }
        self.release();
        unsafe {
            self.screen = GetDC(None);
            if self.screen.0.is_null() {
                bail!("GetDC failed");
            }
            self.memory = CreateCompatibleDC(Some(self.screen));
            if self.memory.0.is_null() {
                bail!("CreateCompatibleDC failed");
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            self.bitmap = CreateDIBSection(
                Some(self.screen),
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            )
            .context("CreateDIBSection failed")?;
            if bits.is_null() {
                bail!("CreateDIBSection returned null buffer");
            }
            let prev = SelectObject(self.memory, HGDIOBJ(self.bitmap.0));
            if prev.0.is_null() || prev.0 as isize == -1 {
                bail!("SelectObject failed");
            }
            self.previous = prev;
            self.bits = bits.cast::<u8>();
            self.width = width;
            self.height = height;
        }
        Ok(())
    }

    /// Capture desktop `rect` into the internal DIB as top-down BGRA (alpha forced to 255).
    /// When `draw_cursor` is true, composites the current mouse cursor onto the DIB.
    pub fn capture_bgra(&mut self, rect: Rect, draw_cursor: bool) -> Result<&[u8]> {
        let width = i32::try_from(rect.width).context("width too large")?;
        let height = i32::try_from(rect.height).context("height too large")?;
        let len = (rect.width as usize)
            .checked_mul(rect.height as usize)
            .and_then(|n| n.checked_mul(4))
            .filter(|n| *n > 0 && *n <= isize::MAX as usize)
            .context("invalid capture size")?;
        self.ensure(width, height)?;
        unsafe {
            BitBlt(
                self.memory,
                0,
                0,
                width,
                height,
                Some(self.screen),
                rect.x,
                rect.y,
                SRCCOPY | CAPTUREBLT,
            )
            .context("GDI BitBlt failed")?;

            if draw_cursor {
                draw_cursor_onto_dc(self.memory, rect);
            }

            let slice = std::slice::from_raw_parts_mut(self.bits, len);
            // Force opaque alpha channel without altering BGR order.
            for chunk in slice.chunks_exact_mut(4) {
                chunk[3] = 255;
            }
            Ok(std::slice::from_raw_parts(self.bits, len))
        }
    }

    pub fn capture_rgba(&mut self, rect: Rect, draw_cursor: bool) -> Result<Vec<u8>> {
        let bgra = self.capture_bgra(rect, draw_cursor)?;
        let mut rgba = bgra.to_vec();
        bgra_to_rgba_in_place(&mut rgba);
        Ok(rgba)
    }
}

pub fn bgra_to_rgba_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
}

/// Draw the current system cursor relative to `rect` onto a compatible DC.
pub unsafe fn draw_cursor_onto_dc(hdc: HDC, rect: Rect) {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if GetCursorInfo(&mut ci).is_err() || (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.is_invalid()
    {
        return;
    }
    let mut ii = ICONINFO::default();
    let (hx, hy) = if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
        let hx = ii.xHotspot as i32;
        let hy = ii.yHotspot as i32;
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
        }
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
        }
        (hx, hy)
    } else {
        (0, 0)
    };
    let cx = ci.ptScreenPos.x - rect.x - hx;
    let cy = ci.ptScreenPos.y - rect.y - hy;
    let _ = DrawIconEx(hdc, cx, cy, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL);
}

/// Convenience one-shot RGBA capture via GDI.
pub(crate) fn capture(rect: Rect) -> Result<Vec<u8>> {
    let mut surface = GdiSurface::default();
    surface.capture_rgba(rect, false)
}

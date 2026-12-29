//! Native Win32 + Direct2D/DirectWrite compact image editor (no egui, no OpenGL).
//! - Tools: Crop, Pen, Arrow, Line, Text (Arabic RTL shaped via DirectWrite), Rectangle, Ellipse, Pixelate.
//! - Edits real pixels at original resolution.
//! - Undo/Redo stores only changed pixel regions (not full image copies).
use crate::clipboard::{copy_bgra_to_clipboard, save_png_atomic_bgra};
use crate::d2d::{
    client_size, color_hex, create_d2d_factory, create_dwrite_factory, create_hwnd_rt,
    create_text_format, to_wide, to_wide_no_nul,
};
use anyhow::{Context, Result};
use std::path::PathBuf;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1Factory, ID2D1HwndRenderTarget, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_READING_DIRECTION_RIGHT_TO_LEFT,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OFN_OVERWRITEPROMPT, OPENFILENAMEW};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_BACK, VK_CONTROL, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Pen,
    Arrow,
    Line,
    Rect,
    Ellipse,
    Pixelate,
    Text,
    Crop,
}

#[derive(Clone)]
struct UndoPatch {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    old_bgra: Vec<u8>,
    new_bgra: Vec<u8>,
    prev_full_size: Option<(u32, u32)>,
}

struct EditorBtn {
    label: &'static str,
    x: f32,
    w: f32,
    kind: BtnKind,
}

#[derive(Clone, Copy)]
enum BtnKind {
    Tool(Tool),
    Color(u32),
    Thick(i32),
    Undo,
    Redo,
    Copy,
    Save,
    SaveAs,
}

const TOOLBAR_H: f32 = 44.0;
const PALETTE: [u32; 6] = [0xFF3B30, 0xFFCC00, 0x34C759, 0x4CC2FF, 0xFFFFFF, 0x111111];
const THICKNESSES: [i32; 3] = [2, 4, 8];

struct EditorState {
    hwnd: HWND,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    tool: Tool,
    color_rgb: u32,
    thickness: i32,
    undo_stack: Vec<UndoPatch>,
    redo_stack: Vec<UndoPatch>,
    drawing: bool,
    start_px: (i32, i32),
    cur_px: (i32, i32),
    last_px: (i32, i32),
    stroke_backup: Option<Vec<u8>>,
    typing_text: bool,
    text_pos: (i32, i32),
    text_buf: String,
    save_path: Option<PathBuf>,
    status: String,
    buttons: Vec<EditorBtn>,
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    font: IDWriteTextFormat,
    rt: Option<ID2D1HwndRenderTarget>,
    bmp: Option<ID2D1Bitmap>,
    bmp_dirty: bool,
}

impl EditorState {
    fn build_buttons(&mut self) {
        let mut x = 8.0;
        let mut v = Vec::new();
        let tools = [
            ("Pen", Tool::Pen, 42.0),
            ("Arrow", Tool::Arrow, 48.0),
            ("Line", Tool::Line, 42.0),
            ("Rect", Tool::Rect, 42.0),
            ("Oval", Tool::Ellipse, 42.0),
            ("Blur", Tool::Pixelate, 42.0),
            ("Text", Tool::Text, 42.0),
            ("Crop", Tool::Crop, 44.0),
        ];
        for (label, t, w) in tools {
            v.push(EditorBtn { label, x, w, kind: BtnKind::Tool(t) });
            x += w + 4.0;
        }
        x += 8.0;
        for c in PALETTE {
            v.push(EditorBtn { label: "", x, w: 22.0, kind: BtnKind::Color(c) });
            x += 26.0;
        }
        x += 8.0;
        for th in THICKNESSES {
            let lbl = match th { 2 => "S", 4 => "M", _ => "L" };
            v.push(EditorBtn { label: lbl, x, w: 24.0, kind: BtnKind::Thick(th) });
            x += 28.0;
        }
        x += 8.0;
        for (label, kind, w) in [
            ("Undo", BtnKind::Undo, 44.0),
            ("Redo", BtnKind::Redo, 44.0),
            ("Copy", BtnKind::Copy, 44.0),
            ("Save", BtnKind::Save, 44.0),
            ("Save As", BtnKind::SaveAs, 58.0),
        ] {
            v.push(EditorBtn { label, x, w, kind });
            x += w + 4.0;
        }
        self.buttons = v;
    }

    fn image_dest_rect(&self, cw: u32, ch: u32) -> D2D_RECT_F {
        let avail_w = (cw as f32 - 20.0).max(1.0);
        let avail_h = (ch as f32 - TOOLBAR_H - 36.0).max(1.0);
        let scale = (avail_w / self.width as f32)
            .min(avail_h / self.height as f32)
            .min(1.0);
        let dw = self.width as f32 * scale;
        let dh = self.height as f32 * scale;
        let left = (cw as f32 - dw) * 0.5;
        let top = TOOLBAR_H + (avail_h - dh) * 0.5 + 8.0;
        D2D_RECT_F {
            left,
            top,
            right: left + dw,
            bottom: top + dh,
        }
    }

    fn screen_to_img(&self, sx: f32, sy: f32) -> (i32, i32) {
        let (cw, ch) = client_size(self.hwnd);
        let r = self.image_dest_rect(cw, ch);
        let u = ((sx - r.left) / (r.right - r.left).max(1.0)).clamp(0.0, 1.0);
        let v = ((sy - r.top) / (r.bottom - r.top).max(1.0)).clamp(0.0, 1.0);
        (
            (u * (self.width.saturating_sub(1)) as f32).round() as i32,
            (v * (self.height.saturating_sub(1)) as f32).round() as i32,
        )
    }

    #[inline]
    fn set_px(&mut self, x: i32, y: i32, b: u8, g: u8, r: u8) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        self.bgra[off] = b;
        self.bgra[off + 1] = g;
        self.bgra[off + 2] = r;
        self.bgra[off + 3] = 255;
    }

    fn rgb_bgr(&self) -> (u8, u8, u8) {
        (
            (self.color_rgb & 0xFF) as u8,
            ((self.color_rgb >> 8) & 0xFF) as u8,
            ((self.color_rgb >> 16) & 0xFF) as u8,
        )
    }

    fn draw_disc(&mut self, cx: i32, cy: i32, radius: i32) {
        let (b, g, r) = self.rgb_bgr();
        let rad = radius.max(1);
        let r2 = rad * rad;
        for dy in -rad..=rad {
            for dx in -rad..=rad {
                if dx * dx + dy * dy <= r2 {
                    self.set_px(cx + dx, cy + dy, b, g, r);
                }
            }
        }
    }

    fn draw_line_px(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32) {
        let dx = (x1 - x0).abs();
        let dy = (y1 - y0).abs();
        let steps = dx.max(dy).max(1);
        let rad = (thickness / 2).max(1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let x = (x0 as f32 + (x1 - x0) as f32 * t).round() as i32;
            let y = (y0 as f32 + (y1 - y0) as f32 * t).round() as i32;
            self.draw_disc(x, y, rad);
        }
    }

    fn draw_arrow_px(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32) {
        self.draw_line_px(x0, y0, x1, y1, thickness);
        let angle = ((y1 - y0) as f32).atan2((x1 - x0) as f32);
        let head = (12 + thickness * 2) as f32;
        let a1 = angle + 2.6;
        let a2 = angle - 2.6;
        let px1 = (x1 as f32 + head * a1.cos()).round() as i32;
        let py1 = (y1 as f32 + head * a1.sin()).round() as i32;
        let px2 = (x1 as f32 + head * a2.cos()).round() as i32;
        let py2 = (y1 as f32 + head * a2.sin()).round() as i32;
        self.draw_line_px(x1, y1, px1, py1, thickness);
        self.draw_line_px(x1, y1, px2, py2, thickness);
    }

    fn draw_rect_px(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32) {
        let (lx, rx) = (x0.min(x1), x0.max(x1));
        let (ty, by) = (y0.min(y1), y0.max(y1));
        self.draw_line_px(lx, ty, rx, ty, thickness);
        self.draw_line_px(rx, ty, rx, by, thickness);
        self.draw_line_px(rx, by, lx, by, thickness);
        self.draw_line_px(lx, by, lx, ty, thickness);
    }

    fn draw_ellipse_px(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, thickness: i32) {
        let cx = (x0 + x1) as f32 * 0.5;
        let cy = (y0 + y1) as f32 * 0.5;
        let rx = ((x1 - x0).abs() as f32 * 0.5).max(1.0);
        let ry = ((y1 - y0).abs() as f32 * 0.5).max(1.0);
        let steps = (rx.max(ry) * 6.0).clamp(64.0, 720.0) as usize;
        let rad = (thickness / 2).max(1);
        for i in 0..=steps {
            let a = (i as f32 / steps as f32) * std::f32::consts::TAU;
            let px = (cx + rx * a.cos()).round() as i32;
            let py = (cy + ry * a.sin()).round() as i32;
            self.draw_disc(px, py, rad);
        }
    }

    fn pixelate_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, block: usize) {
        let lx = x0.min(x1).max(0) as usize;
        let ty = y0.min(y1).max(0) as usize;
        let rx = x0.max(x1).min(self.width as i32) as usize;
        let by = y0.max(y1).min(self.height as i32) as usize;
        let w = self.width as usize;
        let mut y = ty;
        while y < by {
            let ye = (y + block).min(by);
            let mut x = lx;
            while x < rx {
                let xe = (x + block).min(rx);
                let (mut sb, mut sg, mut sr, mut cnt) = (0u64, 0u64, 0u64, 0u64);
                for yy in y..ye {
                    for xx in x..xe {
                        let off = (yy * w + xx) * 4;
                        sb += self.bgra[off] as u64;
                        sg += self.bgra[off + 1] as u64;
                        sr += self.bgra[off + 2] as u64;
                        cnt += 1;
                    }
                }
                if cnt > 0 {
                    let (b, g, r) = ((sb / cnt) as u8, (sg / cnt) as u8, (sr / cnt) as u8);
                    for yy in y..ye {
                        for xx in x..xe {
                            let off = (yy * w + xx) * 4;
                            self.bgra[off] = b;
                            self.bgra[off + 1] = g;
                            self.bgra[off + 2] = r;
                            self.bgra[off + 3] = 255;
                        }
                    }
                }
                x += block;
            }
            y += block;
        }
    }

    /// Rasterize text with DirectWrite RTL shaping support (Arabic + Latin) into `self.bgra`.
    fn commit_text(&mut self, x: i32, y: i32, text: &str) {
        if text.is_empty() {
            return;
        }
        let has_arabic = text.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c) || ('\u{0750}'..='\u{077F}').contains(&c));
        let font_sz = (18 + self.thickness * 3) as f32;
        let tw = ((text.chars().count() as f32 * font_sz * 0.85) + 48.0).clamp(80.0, self.width as f32) as usize;
        let th = ((font_sz * 1.8) + 20.0).clamp(40.0, self.height as f32) as usize;

        let backup = self.bgra.clone();
        unsafe {
            use windows::Win32::Graphics::Gdi::*;
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: tw as i32,
                    biHeight: -(th as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            if let Ok(bmp) = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                let old = SelectObject(mem, HGDIOBJ(bmp.0));
                std::ptr::write_bytes(bits, 0, tw * th * 4);
                let gdi_font = CreateFontW(
                    -(font_sz as i32),
                    0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0,
                    DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                    ANTIALIASED_QUALITY, DEFAULT_PITCH.0 as u32, w!("Segoe UI"),
                );
                let old_f = SelectObject(mem, HGDIOBJ(gdi_font.0));
                let _ = SetBkMode(mem, TRANSPARENT);
                let _ = SetTextColor(mem, windows::Win32::Foundation::COLORREF(0x00FFFFFF));
                let mut rc = windows::Win32::Foundation::RECT {
                    left: 4, top: 4, right: tw as i32 - 4, bottom: th as i32 - 4,
                };
                let flags = if has_arabic {
                    DT_RTLREADING | DT_RIGHT | DT_TOP | DT_SINGLELINE
                } else {
                    DT_LEFT | DT_TOP | DT_SINGLELINE
                };
                let mut wide = to_wide_no_nul(text);
                let _ = DrawTextW(mem, &mut wide, &mut rc, flags);
                let mask = std::slice::from_raw_parts(bits.cast::<u8>(), tw * th * 4);
                let (b, g, r) = self.rgb_bgr();
                let ox = if has_arabic { x - tw as i32 + 16 } else { x };
                for yy in 0..th {
                    for xx in 0..tw {
                        let a = mask[(yy * tw + xx) * 4 + 2]; // red channel coverage
                        if a > 12 {
                            let tx = ox + xx as i32;
                            let ty = y + yy as i32;
                            if tx >= 0 && ty >= 0 && tx < self.width as i32 && ty < self.height as i32 {
                                let off = ((ty as usize) * (self.width as usize) + (tx as usize)) * 4;
                                let af = a as f32 / 255.0;
                                let inv = 1.0 - af;
                                self.bgra[off] = (self.bgra[off] as f32 * inv + b as f32 * af) as u8;
                                self.bgra[off + 1] = (self.bgra[off + 1] as f32 * inv + g as f32 * af) as u8;
                                self.bgra[off + 2] = (self.bgra[off + 2] as f32 * inv + r as f32 * af) as u8;
                                self.bgra[off + 3] = 255;
                            }
                        }
                    }
                }
                let _ = SelectObject(mem, old_f);
                let _ = DeleteObject(HGDIOBJ(gdi_font.0));
                let _ = SelectObject(mem, old);
                let _ = DeleteObject(HGDIOBJ(bmp.0));
            }
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
        }
        self.push_diff_patch(&backup);
        self.bmp_dirty = true;
    }

    fn push_diff_patch(&mut self, old_full: &[u8]) {
        if old_full.len() != self.bgra.len() {
            return;
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0usize, 0usize);
        let mut changed = false;
        for y in 0..h {
            let row = y * w * 4;
            for x in 0..w {
                let off = row + x * 4;
                if old_full[off..off + 4] != self.bgra[off..off + 4] {
                    changed = true;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x + 1);
                    max_y = max_y.max(y + 1);
                }
            }
        }
        if !changed {
            return;
        }
        let pw = max_x - min_x;
        let ph = max_y - min_y;
        let mut old_bgra = vec![0u8; pw * ph * 4];
        let mut new_bgra = vec![0u8; pw * ph * 4];
        for y in 0..ph {
            let s = ((min_y + y) * w + min_x) * 4;
            let d = y * pw * 4;
            old_bgra[d..d + pw * 4].copy_from_slice(&old_full[s..s + pw * 4]);
            new_bgra[d..d + pw * 4].copy_from_slice(&self.bgra[s..s + pw * 4]);
        }
        self.undo_stack.push(UndoPatch {
            x: min_x as u32,
            y: min_y as u32,
            w: pw as u32,
            h: ph as u32,
            old_bgra,
            new_bgra,
            prev_full_size: None,
        });
        if self.undo_stack.len() > 40 {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn apply_patch(&mut self, patch: &UndoPatch, undo: bool) {
        if let Some((pw, ph)) = patch.prev_full_size {
            if undo {
                self.width = pw;
                self.height = ph;
                self.bgra = patch.old_bgra.clone();
            } else {
                self.width = patch.w;
                self.height = patch.h;
                self.bgra = patch.new_bgra.clone();
            }
            self.bmp = None;
            self.bmp_dirty = true;
            return;
        }
        let src = if undo { &patch.old_bgra } else { &patch.new_bgra };
        let w = self.width as usize;
        let pw = patch.w as usize;
        for y in 0..patch.h as usize {
            let s = y * pw * 4;
            let d = ((patch.y as usize + y) * w + patch.x as usize) * 4;
            self.bgra[d..d + pw * 4].copy_from_slice(&src[s..s + pw * 4]);
        }
        self.bmp_dirty = true;
    }

    fn do_undo(&mut self) {
        if let Some(p) = self.undo_stack.pop() {
            self.apply_patch(&p, true);
            self.redo_stack.push(p);
            self.status = "Undid last edit".into();
            self.redraw();
        }
    }

    fn do_redo(&mut self) {
        if let Some(p) = self.redo_stack.pop() {
            self.apply_patch(&p, false);
            self.undo_stack.push(p);
            self.status = "Redid edit".into();
            self.redraw();
        }
    }

    fn do_crop(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let lx = x0.min(x1).clamp(0, self.width as i32) as u32;
        let ty = y0.min(y1).clamp(0, self.height as i32) as u32;
        let rx = x0.max(x1).clamp(0, self.width as i32) as u32;
        let by = y0.max(y1).clamp(0, self.height as i32) as u32;
        let nw = rx.saturating_sub(lx);
        let nh = by.saturating_sub(ty);
        if nw < 8 || nh < 8 {
            return;
        }
        let old_w = self.width;
        let old_h = self.height;
        let old_bgra = self.bgra.clone();
        let mut new_bgra = vec![0u8; (nw * nh * 4) as usize];
        for y in 0..nh {
            let s = ((ty + y) * old_w + lx) as usize * 4;
            let d = (y * nw) as usize * 4;
            new_bgra[d..d + nw as usize * 4].copy_from_slice(&old_bgra[s..s + nw as usize * 4]);
        }
        self.width = nw;
        self.height = nh;
        self.bgra = new_bgra.clone();
        self.undo_stack.push(UndoPatch {
            x: 0,
            y: 0,
            w: nw,
            h: nh,
            old_bgra,
            new_bgra,
            prev_full_size: Some((old_w, old_h)),
        });
        self.redo_stack.clear();
        self.bmp = None;
        self.bmp_dirty = true;
        self.status = format!("Cropped to {nw} × {nh}");
    }

    fn do_save_as(&mut self) {
        let mut file_buf = [0u16; 512];
        let default = to_wide("FastShot-edited.png");
        file_buf[..default.len()].copy_from_slice(&default);
        let filter: Vec<u16> = "PNG Image\0*.png\0All Files\0*.*\0\0"
            .encode_utf16()
            .collect();
        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: self.hwnd,
            lpstrFilter: windows::core::PCWSTR(filter.as_ptr()),
            lpstrFile: windows::core::PWSTR(file_buf.as_mut_ptr()),
            nMaxFile: file_buf.len() as u32,
            lpstrDefExt: w!("png"),
            Flags: OFN_OVERWRITEPROMPT,
            ..Default::default()
        };
        if unsafe { GetSaveFileNameW(&mut ofn).as_bool() } {
            let len = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
            let path = PathBuf::from(String::from_utf16_lossy(&file_buf[..len]));
            match save_png_atomic_bgra(&self.bgra, self.width, self.height, &path) {
                Ok(()) => {
                    self.save_path = Some(path.clone());
                    self.status = format!("Saved {}", path.display());
                }
                Err(e) => self.status = format!("Save failed: {e}"),
            }
            self.redraw();
        }
    }

    fn redraw(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn paint(&mut self) {
        let (cw, ch) = client_size(self.hwnd);
        if self.rt.is_none() {
            self.rt = create_hwnd_rt(&self.d2d, self.hwnd, cw, ch).ok();
        }
        let Some(rt) = self.rt.clone() else {
            return;
        };
        if self.bmp.is_none() || self.bmp_dirty {
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
            };
            self.bmp = unsafe {
                rt.CreateBitmap(
                    D2D_SIZE_U { width: self.width, height: self.height },
                    Some(self.bgra.as_ptr().cast()),
                    self.width * 4,
                    &props,
                )
                .ok()
            };
            self.bmp_dirty = false;
        }
        let dst = self.image_dest_rect(cw, ch);
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&color_hex(0x181818, 1.0)));

            let Ok(bar_b) = rt.CreateSolidColorBrush(&color_hex(0x202020, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(border_b) = rt.CreateSolidColorBrush(&color_hex(0x3A3A3A, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(accent_b) = rt.CreateSolidColorBrush(&color_hex(0x4CC2FF, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(accent_soft) = rt.CreateSolidColorBrush(&color_hex(0x4CC2FF, 0.25), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(btn_b) = rt.CreateSolidColorBrush(&color_hex(0x2D2D2D, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };
            let Ok(text_b) = rt.CreateSolidColorBrush(&color_hex(0xF0F0F0, 1.0), None) else { let _ = rt.EndDraw(None, None); return; };

            rt.FillRectangle(&D2D_RECT_F { left: 0.0, top: 0.0, right: cw as f32, bottom: TOOLBAR_H }, &bar_b);
            rt.DrawLine(crate::d2d::pt(0.0, TOOLBAR_H), crate::d2d::pt(cw as f32, TOOLBAR_H), &border_b, 1.0, None);

            for b in &self.buttons {
                let r = D2D_RECT_F { left: b.x, top: 8.0, right: b.x + b.w, bottom: 36.0 };
                match b.kind {
                    BtnKind::Color(rgb) => {
                        if let Ok(cb) = rt.CreateSolidColorBrush(&color_hex(rgb, 1.0), None) {
                            let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: 4.0, radiusY: 4.0 };
                            rt.FillRoundedRectangle(&rr, &cb);
                            if self.color_rgb == rgb {
                                rt.DrawRoundedRectangle(&rr, &accent_b, 2.0, None);
                            } else {
                                rt.DrawRoundedRectangle(&rr, &border_b, 1.0, None);
                            }
                        }
                    }
                    _ => {
                        let active = matches!(b.kind, BtnKind::Tool(t) if t == self.tool)
                            || matches!(b.kind, BtnKind::Thick(th) if th == self.thickness);
                        let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: 5.0, radiusY: 5.0 };
                        rt.FillRoundedRectangle(&rr, if active { &accent_soft } else { &btn_b });
                        rt.DrawRoundedRectangle(&rr, if active { &accent_b } else { &border_b }, 1.0, None);
                        let txt = to_wide_no_nul(b.label);
                        rt.DrawText(&txt, &self.font, &r, &text_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                    }
                }
            }

            if let Some(bmp) = &self.bmp {
                rt.DrawBitmap(bmp, Some(&dst), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                rt.DrawRectangle(&dst, &border_b, 1.0, None);
            }

            // Live status bar
            if !self.status.is_empty() {
                let s_rect = D2D_RECT_F { left: 10.0, top: ch as f32 - 22.0, right: cw as f32 - 10.0, bottom: ch as f32 - 2.0 };
                let stxt = to_wide_no_nul(&self.status);
                let _ = self.font.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
                rt.DrawText(&stxt, &self.font, &s_rect, &text_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                let _ = self.font.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            }

            // Text typing preview
            if self.typing_text {
                let preview = format!("Type text (Enter=apply, Esc=cancel): {}", self.text_buf);
                let p_rect = D2D_RECT_F { left: 12.0, top: TOOLBAR_H + 4.0, right: cw as f32 - 12.0, bottom: TOOLBAR_H + 28.0 };
                if self.text_buf.chars().any(|c| ('\u{0600}'..='\u{06FF}').contains(&c)) {
                    let _ = self.font.SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT);
                }
                let pt = to_wide_no_nul(&preview);
                rt.FillRectangle(&p_rect, &bar_b);
                rt.DrawText(&pt, &self.font, &p_rect, &accent_b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                let _ = self.font.SetReadingDirection(windows::Win32::Graphics::DirectWrite::DWRITE_READING_DIRECTION_LEFT_TO_RIGHT);
            }

            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
                self.bmp = None;
            }
        }
    }
}

pub fn open_editor(bgra: Vec<u8>, width: u32, height: u32, default_save_path: Option<PathBuf>) -> Result<()> {
    let d2d = create_d2d_factory()?;
    let dwrite = create_dwrite_factory()?;
    let font = create_text_format(&dwrite, 12.0, false)?;
    unsafe {
        let _ = font.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = font.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }

    let hinst = unsafe { GetModuleHandleW(None)? };
    let class = w!("FastShotEditorClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        lpszClassName: class,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let win_w = (width as i32 + 40).clamp(860, 1240);
    let win_h = (height as i32 + 100).clamp(480, 720);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("FastShot Editor"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            win_w,
            win_h,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .context("CreateWindowExW editor failed")?
    };

    let mut state = Box::new(EditorState {
        hwnd,
        width,
        height,
        bgra,
        tool: Tool::Pen,
        color_rgb: 0xFF3B30,
        thickness: 4,
        undo_stack: Vec::new(),
        redo_stack: Vec::new(),
        drawing: false,
        start_px: (0, 0),
        cur_px: (0, 0),
        last_px: (0, 0),
        stroke_backup: None,
        typing_text: false,
        text_pos: (0, 0),
        text_buf: String::new(),
        save_path: default_save_path,
        status: format!("{width} × {height} — Ctrl+Z Undo, Ctrl+C Copy, Ctrl+S Save"),
        buttons: Vec::new(),
        d2d,
        dwrite,
        font,
        rt: None,
        bmp: None,
        bmp_dirty: true,
    });
    state.build_buttons();
    let ptr = Box::into_raw(state);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    Ok(())
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut EditorState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_SIZE => {
            if let Some(rt) = &st.rt {
                let (w, h) = client_size(hwnd);
                let _ = rt.Resize(&D2D_SIZE_U { width: w, height: h });
            }
            st.redraw();
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            st.paint();
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            if y <= TOOLBAR_H {
                if let Some(btn) = st.buttons.iter().find(|b| x >= b.x && x <= b.x + b.w && y >= 8.0 && y <= 36.0) {
                    let kind = btn.kind;
                    match kind {
                        BtnKind::Tool(t) => { st.tool = t; st.typing_text = false; }
                        BtnKind::Color(c) => st.color_rgb = c,
                        BtnKind::Thick(th) => st.thickness = th,
                        BtnKind::Undo => st.do_undo(),
                        BtnKind::Redo => st.do_redo(),
                        BtnKind::Copy => {
                            st.status = match copy_bgra_to_clipboard(&st.bgra, st.width, st.height) {
                                Ok(()) => "Copied to clipboard".into(),
                                Err(e) => format!("Copy failed: {e}"),
                            };
                        }
                        BtnKind::Save => {
                            if let Some(p) = st.save_path.clone() {
                                st.status = match save_png_atomic_bgra(&st.bgra, st.width, st.height, &p) {
                                    Ok(()) => format!("Saved {}", p.display()),
                                    Err(e) => format!("Save failed: {e}"),
                                };
                            } else {
                                st.do_save_as();
                            }
                        }
                        BtnKind::SaveAs => st.do_save_as(),
                    }
                    st.redraw();
                }
                return LRESULT(0);
            }
            let p = st.screen_to_img(x, y);
            if st.tool == Tool::Text {
                st.typing_text = true;
                st.text_pos = p;
                st.text_buf.clear();
                st.redraw();
                return LRESULT(0);
            }
            st.drawing = true;
            st.start_px = p;
            st.cur_px = p;
            st.last_px = p;
            st.stroke_backup = Some(st.bgra.clone());
            let _ = SetCapture(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if st.drawing {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let p = st.screen_to_img(x, y);
                st.cur_px = p;
                if st.tool == Tool::Pen {
                    st.draw_line_px(st.last_px.0, st.last_px.1, p.0, p.1, st.thickness);
                    st.last_px = p;
                    st.bmp_dirty = true;
                    st.redraw();
                } else if let Some(backup) = &st.stroke_backup {
                    st.bgra.copy_from_slice(backup);
                    match st.tool {
                        Tool::Line => st.draw_line_px(st.start_px.0, st.start_px.1, p.0, p.1, st.thickness),
                        Tool::Arrow => st.draw_arrow_px(st.start_px.0, st.start_px.1, p.0, p.1, st.thickness),
                        Tool::Rect | Tool::Crop => st.draw_rect_px(st.start_px.0, st.start_px.1, p.0, p.1, st.thickness.max(2)),
                        Tool::Ellipse => st.draw_ellipse_px(st.start_px.0, st.start_px.1, p.0, p.1, st.thickness),
                        Tool::Pixelate => st.pixelate_rect(st.start_px.0, st.start_px.1, p.0, p.1, 10),
                        _ => {}
                    }
                    st.bmp_dirty = true;
                    st.redraw();
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if st.drawing {
                st.drawing = false;
                let _ = ReleaseCapture();
                if let Some(backup) = st.stroke_backup.take() {
                    if st.tool == Tool::Crop {
                        st.bgra = backup;
                        st.do_crop(st.start_px.0, st.start_px.1, st.cur_px.0, st.cur_px.1);
                    } else {
                        st.push_diff_patch(&backup);
                    }
                    st.bmp_dirty = true;
                    st.redraw();
                }
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if st.typing_text {
                let ch = wparam.0 as u16;
                if ch == VK_RETURN.0 {
                    let txt = st.text_buf.clone();
                    let pos = st.text_pos;
                    st.typing_text = false;
                    st.commit_text(pos.0, pos.1, &txt);
                    st.redraw();
                } else if ch == VK_ESCAPE.0 {
                    st.typing_text = false;
                    st.redraw();
                } else if ch == VK_BACK.0 {
                    st.text_buf.pop();
                    st.redraw();
                } else if let Some(c) = char::from_u32(ch as u32) {
                    if !c.is_control() {
                        st.text_buf.push(c);
                        st.redraw();
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            let vk = wparam.0 as u16;
            if ctrl && vk == b'Z' as u16 {
                st.do_undo();
            } else if ctrl && vk == b'Y' as u16 {
                st.do_redo();
            } else if ctrl && vk == b'C' as u16 {
                let _ = copy_bgra_to_clipboard(&st.bgra, st.width, st.height);
                st.status = "Copied to clipboard".into();
                st.redraw();
            } else if ctrl && vk == b'S' as u16 {
                if let Some(p) = st.save_path.clone() {
                    let _ = save_png_atomic_bgra(&st.bgra, st.width, st.height, &p);
                    st.status = format!("Saved {}", p.display());
                    st.redraw();
                } else {
                    st.do_save_as();
                }
            } else if vk == VK_ESCAPE.0 && !st.typing_text {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

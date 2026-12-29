//! Native frozen-screen selection overlay.
//! - Uses pre-captured BGRA frame (menus & tooltips remain frozen in place).
//! - Renders dimmed desktop (40% darken) with full-brightness selection via fast GDI DIBs.
//! - Supports Rectangle, Freeform, Window (DWMWA_EXTENDED_FRAME_BOUNDS), Screen, and All modes.
//! - Draws live W x H pill label and a crisp pixel magnifier near the cursor.
use crate::d2d::to_wide;
use crate::settings::SourceType;
use anyhow::{Context, Result};
use fastshot_capture_core::{window_at_point, Display, Rect};
use std::ffi::c_void;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_OVERLAY_DONE: u32 = WM_APP + 102;
pub const WM_APP_OVERLAY_CANCEL: u32 = WM_APP + 104;

pub struct CapturedRegion {
    pub rect: Rect,
    pub bgra: Vec<u8>,
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Dib {
    fn from_bgra(screen_dc: HDC, w: i32, h: i32, src: &[u8]) -> Result<Self> {
        unsafe {
            let dc = CreateCompatibleDC(Some(screen_dc));
            if dc.0.is_null() {
                anyhow::bail!("CreateCompatibleDC failed");
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(Some(screen_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("CreateDIBSection failed")?;
            if bits.is_null() {
                let _ = DeleteDC(dc);
                anyhow::bail!("CreateDIBSection returned null");
            }
            let old = SelectObject(dc, HGDIOBJ(bmp.0));
            std::ptr::copy_nonoverlapping(src.as_ptr(), bits.cast::<u8>(), src.len());
            Ok(Self {
                dc,
                bmp,
                old,
                bits: bits.cast::<u8>(),
                w,
                h,
            })
        }
    }

    fn empty(screen_dc: HDC, w: i32, h: i32) -> Result<Self> {
        let len = (w as usize) * (h as usize) * 4;
        unsafe {
            let dc = CreateCompatibleDC(Some(screen_dc));
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(Some(screen_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .context("CreateDIBSection backbuffer failed")?;
            let old = SelectObject(dc, HGDIOBJ(bmp.0));
            if !bits.is_null() && len > 0 {
                std::ptr::write_bytes(bits, 0, len);
            }
            Ok(Self {
                dc,
                bmp,
                old,
                bits: bits.cast::<u8>(),
                w,
                h,
            })
        }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            if !self.old.0.is_null() {
                let _ = SelectObject(self.dc, self.old);
            }
            if !self.bmp.0.is_null() {
                let _ = DeleteObject(HGDIOBJ(self.bmp.0));
            }
            if !self.dc.0.is_null() {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

struct OverlayState {
    hwnd: HWND,
    notify_hwnd: HWND,
    virtual_rect: Rect,
    displays: Vec<Display>,
    source: SourceType,
    exclude_hwnds: Vec<isize>,
    frozen_bgra: Vec<u8>,
    dib_full: Dib,
    dib_dim: Dib,
    dib_back: Dib,
    dragging: bool,
    start_pt: POINT,
    cur_pt: POINT,
    freeform_pts: Vec<POINT>,
    hover_rect: Option<Rect>,
    hover_title: String,
    result: Option<CapturedRegion>,
    accent_pen: HPEN,
    accent_pen2: HPEN,
    label_font: HFONT,
}

impl OverlayState {
    fn selection_rect(&self) -> Option<Rect> {
        match self.source {
            SourceType::Rectangle => {
                if !self.dragging {
                    return None;
                }
                let x0 = self.start_pt.x.min(self.cur_pt.x);
                let y0 = self.start_pt.y.min(self.cur_pt.y);
                let x1 = self.start_pt.x.max(self.cur_pt.x);
                let y1 = self.start_pt.y.max(self.cur_pt.y);
                let w = (x1 - x0).max(0) as u32;
                let h = (y1 - y0).max(0) as u32;
                (w >= 2 && h >= 2).then_some(Rect {
                    x: self.virtual_rect.x + x0,
                    y: self.virtual_rect.y + y0,
                    width: w,
                    height: h,
                })
            }
            SourceType::Freeform => {
                if self.freeform_pts.len() < 3 {
                    return None;
                }
                let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                for p in &self.freeform_pts {
                    x0 = x0.min(p.x);
                    y0 = y0.min(p.y);
                    x1 = x1.max(p.x);
                    y1 = y1.max(p.y);
                }
                let w = (x1 - x0).max(0) as u32;
                let h = (y1 - y0).max(0) as u32;
                (w >= 2 && h >= 2).then_some(Rect {
                    x: self.virtual_rect.x + x0,
                    y: self.virtual_rect.y + y0,
                    width: w,
                    height: h,
                })
            }
            SourceType::Window | SourceType::Screen => self.hover_rect,
            SourceType::All => Some(self.virtual_rect),
        }
    }

    fn update_hover(&mut self, cx: i32, cy: i32) {
        let sx = self.virtual_rect.x + cx;
        let sy = self.virtual_rect.y + cy;
        match self.source {
            SourceType::Window => {
                if let Some(w) = window_at_point(sx, sy, &self.exclude_hwnds) {
                    self.hover_rect = w.rect.intersection(self.virtual_rect);
                    self.hover_title = w.title;
                } else {
                    self.hover_rect = None;
                    self.hover_title.clear();
                }
            }
            SourceType::Screen => {
                self.hover_rect = self
                    .displays
                    .iter()
                    .find(|d| d.rect.contains_point(sx, sy))
                    .map(|d| d.rect);
                self.hover_title.clear();
            }
            SourceType::All => {
                self.hover_rect = Some(self.virtual_rect);
                self.hover_title.clear();
            }
            _ => {}
        }
    }

    fn crop_frozen(&self, rect: Rect) -> Vec<u8> {
        let rx = (rect.x - self.virtual_rect.x).max(0) as usize;
        let ry = (rect.y - self.virtual_rect.y).max(0) as usize;
        let rw = rect.width as usize;
        let rh = rect.height as usize;
        let vw = self.virtual_rect.width as usize;
        let mut out = vec![0u8; rw * rh * 4];
        for y in 0..rh {
            let src_y = ry + y;
            if src_y >= self.virtual_rect.height as usize {
                break;
            }
            let copy_w = rw.min(vw.saturating_sub(rx));
            let s_off = (src_y * vw + rx) * 4;
            let d_off = y * rw * 4;
            out[d_off..d_off + copy_w * 4]
                .copy_from_slice(&self.frozen_bgra[s_off..s_off + copy_w * 4]);
        }
        out
    }

    fn finish_selection(&mut self, rect: Rect) {
        let Some(clipped) = rect.intersection(self.virtual_rect) else {
            return;
        };
        if clipped.width < 2 || clipped.height < 2 {
            return;
        }
        let bgra = self.crop_frozen(clipped);
        self.result = Some(CapturedRegion { rect: clipped, bgra });
        unsafe {
            let _ = PostMessageW(
                Some(self.notify_hwnd),
                WM_APP_OVERLAY_DONE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    fn paint(&mut self, hdc: HDC) {
        let vw = self.virtual_rect.width as i32;
        let vh = self.virtual_rect.height as i32;
        let back = self.dib_back.dc;

        unsafe {
            // 1. Copy dimmed frozen desktop into backbuffer.
            let _ = BitBlt(back, 0, 0, vw, vh, Some(self.dib_dim.dc), 0, 0, SRCCOPY);

            let sel = self.selection_rect();

            // 2. Reveal selected region at full brightness.
            if let Some(r) = sel {
                let lx = r.x - self.virtual_rect.x;
                let ly = r.y - self.virtual_rect.y;
                let lw = r.width as i32;
                let lh = r.height as i32;
                let _ = BitBlt(back, lx, ly, lw, lh, Some(self.dib_full.dc), lx, ly, SRCCOPY);

                // Accent border
                let pen = if matches!(self.source, SourceType::Window | SourceType::Screen) {
                    self.accent_pen2
                } else {
                    self.accent_pen
                };
                let old_pen = SelectObject(back, HGDIOBJ(pen.0));
                let old_br = SelectObject(back, GetStockObject(NULL_BRUSH));
                let _ = Rectangle(back, lx, ly, lx + lw, ly + lh);
                let _ = SelectObject(back, old_br);
                let _ = SelectObject(back, old_pen);

                // Live W x H pill label
                let label = if !self.hover_title.is_empty() && self.source == SourceType::Window {
                    let short: String = self.hover_title.chars().take(36).collect();
                    format!("{} × {}  •  {}", r.width, r.height, short)
                } else {
                    format!("{} × {}", r.width, r.height)
                };
                self.draw_pill(back, lx + 4, (ly - 28).max(4), &label);
            }

            // Freeform polyline preview
            if self.source == SourceType::Freeform && self.freeform_pts.len() >= 2 {
                let old_pen = SelectObject(back, HGDIOBJ(self.accent_pen2.0));
                let _ = Polyline(back, &self.freeform_pts);
                let _ = SelectObject(back, old_pen);
            }

            // 3. Pixel magnifier near cursor in Rectangle / Freeform mode
            if matches!(self.source, SourceType::Rectangle | SourceType::Freeform) {
                self.draw_magnifier(back, self.cur_pt.x, self.cur_pt.y);
            }

            // 4. Blit completed frame to screen
            let _ = BitBlt(hdc, 0, 0, vw, vh, Some(back), 0, 0, SRCCOPY);
        }
    }

    unsafe fn draw_pill(&self, dc: HDC, x: i32, y: i32, text: &str) {
        let wide = to_wide(text);
        let old_f = SelectObject(dc, HGDIOBJ(self.label_font.0));
        let mut sz = windows::Win32::Foundation::SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide[..wide.len() - 1], &mut sz);
        let pw = sz.cx + 16;
        let ph = sz.cy + 8;
        let x = x.clamp(4, (self.virtual_rect.width as i32 - pw - 4).max(4));
        let y = y.clamp(4, (self.virtual_rect.height as i32 - ph - 4).max(4));

        let bg = CreateSolidBrush(COLORREF(0x00202020));
        let border = CreatePen(PS_SOLID, 1, COLORREF(0x003A3A3A));
        let old_b = SelectObject(dc, HGDIOBJ(bg.0));
        let old_p = SelectObject(dc, HGDIOBJ(border.0));
        let _ = RoundRect(dc, x, y, x + pw, y + ph, 8, 8);
        let _ = SelectObject(dc, old_p);
        let _ = SelectObject(dc, old_b);
        let _ = DeleteObject(HGDIOBJ(border.0));
        let _ = DeleteObject(HGDIOBJ(bg.0));

        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, COLORREF(0x00F5F5F5));
        let mut rc = RECT {
            left: x + 8,
            top: y + 4,
            right: x + pw - 8,
            bottom: y + ph - 4,
        };
        let _ = DrawTextW(dc, &mut wide.clone()[..wide.len() - 1], &mut rc, DT_SINGLELINE | DT_VCENTER | DT_LEFT);
        let _ = SelectObject(dc, old_f);
    }

    unsafe fn draw_magnifier(&self, dc: HDC, cx: i32, cy: i32) {
        let cell = 6;
        let sample = 15; // 15x15 pixels zoomed to 90x90
        let size = cell * sample;
        let vw = self.virtual_rect.width as i32;
        let vh = self.virtual_rect.height as i32;
        let mx = if cx + 24 + size + 10 < vw { cx + 24 } else { cx - 24 - size };
        let my = if cy + 24 + size + 30 < vh { cy + 24 } else { cy - 24 - size };

        let sx = (cx - sample / 2).clamp(0, (vw - sample).max(0));
        let sy = (cy - sample / 2).clamp(0, (vh - sample).max(0));
        let _ = StretchBlt(
            dc,
            mx,
            my,
            size,
            size,
            Some(self.dib_full.dc),
            sx,
            sy,
            sample,
            sample,
            SRCCOPY,
        );

        let old_p = SelectObject(dc, HGDIOBJ(self.accent_pen.0));
        let old_b = SelectObject(dc, GetStockObject(NULL_BRUSH));
        let _ = Rectangle(dc, mx - 1, my - 1, mx + size + 1, my + size + 1);
        // Center pixel crosshair
        let ccx = mx + (sample / 2) * cell;
        let ccy = my + (sample / 2) * cell;
        let _ = Rectangle(dc, ccx, ccy, ccx + cell + 1, ccy + cell + 1);
        let _ = SelectObject(dc, old_b);
        let _ = SelectObject(dc, old_p);

        // Read cursor pixel RGB
        let px = cx.clamp(0, vw - 1) as usize;
        let py = cy.clamp(0, vh - 1) as usize;
        let off = (py * vw as usize + px) * 4;
        if off + 3 < self.frozen_bgra.len() {
            let b = self.frozen_bgra[off];
            let g = self.frozen_bgra[off + 1];
            let r = self.frozen_bgra[off + 2];
            let txt = format!("#{r:02X}{g:02X}{b:02X}");
            self.draw_pill(dc, mx, my + size + 4, &txt);
        }
    }

    fn redraw(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }
}

impl Drop for OverlayState {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.accent_pen.0));
            let _ = DeleteObject(HGDIOBJ(self.accent_pen2.0));
            let _ = DeleteObject(HGDIOBJ(self.label_font.0));
        }
    }
}

pub struct Overlay {
    pub hwnd: HWND,
    state: *mut OverlayState,
}

impl Overlay {
    pub fn show(
        notify_hwnd: HWND,
        virtual_rect: Rect,
        displays: Vec<Display>,
        frozen_bgra: Vec<u8>,
        source: SourceType,
        exclude_hwnds: Vec<isize>,
    ) -> Result<Self> {
        let w = virtual_rect.width as i32;
        let h = virtual_rect.height as i32;

        // Precompute 40% dimmed desktop buffer once.
        let mut dimmed = frozen_bgra.clone();
        for px in dimmed.chunks_exact_mut(4) {
            px[0] = ((px[0] as u16 * 153) >> 8) as u8; // * 0.60
            px[1] = ((px[1] as u16 * 153) >> 8) as u8;
            px[2] = ((px[2] as u16 * 153) >> 8) as u8;
        }

        let screen_dc = unsafe { GetDC(None) };
        let dib_full = Dib::from_bgra(screen_dc, w, h, &frozen_bgra)?;
        let dib_dim = Dib::from_bgra(screen_dc, w, h, &dimmed)?;
        let dib_back = Dib::empty(screen_dc, w, h)?;
        unsafe {
            let _ = ReleaseDC(None, screen_dc);
        }

        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotOverlayClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_CROSS).unwrap_or_default() },
            lpszClassName: class,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class,
                w!("FastShot Overlay"),
                WS_POPUP,
                virtual_rect.x,
                virtual_rect.y,
                w,
                h,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .context("CreateWindowExW overlay failed")?
        };

        let accent_pen = unsafe { CreatePen(PS_SOLID, 1, COLORREF(0x00FFC24C)) }; // #4CC2FF in BGR
        let accent_pen2 = unsafe { CreatePen(PS_SOLID, 2, COLORREF(0x00FFC24C)) };
        let label_font = unsafe {
            CreateFontW(
                -13,
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Segoe UI"),
            )
        };

        let mut cur = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
        }
        cur.x -= virtual_rect.x;
        cur.y -= virtual_rect.y;

        let mut exclude = exclude_hwnds;
        exclude.push(hwnd.0 as isize);

        let state = Box::into_raw(Box::new(OverlayState {
            hwnd,
            notify_hwnd,
            virtual_rect,
            displays,
            source,
            exclude_hwnds: exclude,
            frozen_bgra,
            dib_full,
            dib_dim,
            dib_back,
            dragging: false,
            start_pt: cur,
            cur_pt: cur,
            freeform_pts: Vec::new(),
            hover_rect: None,
            hover_title: String::new(),
            result: None,
            accent_pen,
            accent_pen2,
            label_font,
        }));

        unsafe {
            (*state).update_hover(cur.x, cur.y);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
        Ok(Self { hwnd, state })
    }

    pub fn set_source(&mut self, source: SourceType) {
        unsafe {
            if !self.state.is_null() {
                let s = &mut *self.state;
                s.source = source;
                s.dragging = false;
                s.freeform_pts.clear();
                s.update_hover(s.cur_pt.x, s.cur_pt.y);
                s.redraw();
            }
        }
    }

    pub fn take_result(&mut self) -> Option<CapturedRegion> {
        unsafe {
            if self.state.is_null() {
                None
            } else {
                (*self.state).result.take()
            }
        }
    }

    pub fn hwnd_raw(&self) -> isize {
        self.hwnd.0 as isize
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            if !self.state.is_null() {
                drop(Box::from_raw(self.state));
                self.state = std::ptr::null_mut();
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *ptr;
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            state.paint(hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR => {
            let cursor = match state.source {
                SourceType::Rectangle | SourceType::Freeform => IDC_CROSS,
                _ => IDC_HAND,
            };
            if let Ok(c) = LoadCursorW(None, cursor) {
                let _ = SetCursor(Some(c));
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            state.cur_pt = POINT { x, y };
            if state.dragging && state.source == SourceType::Freeform {
                state.freeform_pts.push(state.cur_pt);
            } else if !state.dragging {
                state.update_hover(x, y);
            }
            state.redraw();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            state.cur_pt = POINT { x, y };
            state.start_pt = state.cur_pt;
            match state.source {
                SourceType::Rectangle => {
                    state.dragging = true;
                    let _ = SetCapture(hwnd);
                }
                SourceType::Freeform => {
                    state.dragging = true;
                    state.freeform_pts.clear();
                    state.freeform_pts.push(state.cur_pt);
                    let _ = SetCapture(hwnd);
                }
                SourceType::Window | SourceType::Screen | SourceType::All => {
                    state.update_hover(x, y);
                    if let Some(r) = state.selection_rect() {
                        state.finish_selection(r);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if state.dragging {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                state.cur_pt = POINT { x, y };
                let sel = state.selection_rect();
                state.dragging = false;
                let _ = ReleaseCapture();
                if let Some(r) = sel {
                    state.finish_selection(r);
                } else {
                    state.redraw();
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP | WM_KEYDOWN if msg == WM_RBUTTONUP || wparam.0 as u16 == VK_ESCAPE.0 => {
            if state.dragging {
                let _ = ReleaseCapture();
                state.dragging = false;
            }
            let _ = PostMessageW(
                Some(state.notify_hwnd),
                WM_APP_OVERLAY_CANCEL,
                WPARAM(0),
                LPARAM(0),
            );
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

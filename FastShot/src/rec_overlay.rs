//! Live-screen region/window picker for recording + 2px red border indicator during recording.
//! - Never freezes the desktop (30% dim layered overlay over live screen).
//! - Drag to select, shows W x H pill, rounds dimensions down to even numbers for NV12/H.264.
//! - Border frame sits 2px OUTSIDE the recorded area, click-through, excluded from capture.
use crate::d2d::to_wide;
use crate::settings::SourceType;
use anyhow::{Context, Result};
use fastshot_capture_core::{window_at_point, Rect};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_RECPICK_DONE: u32 = WM_APP + 109;
pub const WM_APP_RECPICK_CANCEL: u32 = WM_APP + 110;

struct PickerState {
    hwnd: HWND,
    notify_hwnd: HWND,
    virtual_rect: Rect,
    source: SourceType,
    dragging: bool,
    start_pt: POINT,
    cur_pt: POINT,
    hover_rect: Option<Rect>,
    hover_title: String,
    exclude_hwnds: Vec<isize>,
    result: Option<Rect>,
    label_font: HFONT,
}

impl PickerState {
    fn selected_rect(&self) -> Option<Rect> {
        match self.source {
            SourceType::Rectangle | SourceType::Freeform => {
                if !self.dragging {
                    return None;
                }
                let x0 = self.start_pt.x.min(self.cur_pt.x);
                let y0 = self.start_pt.y.min(self.cur_pt.y);
                let x1 = self.start_pt.x.max(self.cur_pt.x);
                let y1 = self.start_pt.y.max(self.cur_pt.y);
                let w = ((x1 - x0).max(0) as u32) & !1;
                let h = ((y1 - y0).max(0) as u32) & !1;
                (w >= 16 && h >= 16).then_some(Rect {
                    x: self.virtual_rect.x + x0,
                    y: self.virtual_rect.y + y0,
                    width: w,
                    height: h,
                })
            }
            SourceType::Window => self.hover_rect.map(|r| r.round_down_even()),
            _ => Some(self.virtual_rect.round_down_even()),
        }
    }

    fn paint(&self, hdc: HDC) {
        let vw = self.virtual_rect.width as i32;
        let vh = self.virtual_rect.height as i32;
        unsafe {
            let bg = CreateSolidBrush(COLORREF(0x00000000));
            let rc = RECT { left: 0, top: 0, right: vw, bottom: vh };
            FillRect(hdc, &rc, bg);
            let _ = DeleteObject(HGDIOBJ(bg.0));

            if let Some(r) = self.selected_rect() {
                let lx = r.x - self.virtual_rect.x;
                let ly = r.y - self.virtual_rect.y;
                let lw = r.width as i32;
                let lh = r.height as i32;
                // Punch out clear interior using color key RGB(1,0,1)
                let key = CreateSolidBrush(COLORREF(0x00010001));
                let inner = RECT { left: lx, top: ly, right: lx + lw, bottom: ly + lh };
                FillRect(hdc, &inner, key);
                let _ = DeleteObject(HGDIOBJ(key.0));

                let pen = CreatePen(PS_SOLID, 2, COLORREF(0x005F5AFF)); // #FF5A5F BGR
                let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
                let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));
                let _ = Rectangle(hdc, lx - 1, ly - 1, lx + lw + 1, ly + lh + 1);
                let _ = SelectObject(hdc, old_b);
                let _ = SelectObject(hdc, old_p);
                let _ = DeleteObject(HGDIOBJ(pen.0));

                // Corner resize handles visual
                let hb = CreateSolidBrush(COLORREF(0x00FFC24C));
                for (hx, hy) in [(lx, ly), (lx + lw, ly), (lx, ly + lh), (lx + lw, ly + lh)] {
                    let hr = RECT { left: hx - 4, top: hy - 4, right: hx + 4, bottom: hy + 4 };
                    FillRect(hdc, &hr, hb);
                }
                let _ = DeleteObject(HGDIOBJ(hb.0));

                // W x H label
                let label = if self.source == SourceType::Window && !self.hover_title.is_empty() {
                    let short: String = self.hover_title.chars().take(32).collect();
                    format!("{} × {} • {}", r.width, r.height, short)
                } else {
                    format!("{} × {}", r.width, r.height)
                };
                let wide = to_wide(&label);
                let old_f = SelectObject(hdc, HGDIOBJ(self.label_font.0));
                let mut sz = windows::Win32::Foundation::SIZE::default();
                let _ = GetTextExtentPoint32W(hdc, &wide[..wide.len() - 1], &mut sz);
                let px = (lx + 4).clamp(4, (vw - sz.cx - 20).max(4));
                let py = (ly - 28).clamp(4, (vh - 28).max(4));
                let pb = CreateSolidBrush(COLORREF(0x00242020));
                let pr = RECT { left: px, top: py, right: px + sz.cx + 16, bottom: py + sz.cy + 8 };
                FillRect(hdc, &pr, pb);
                let _ = DeleteObject(HGDIOBJ(pb.0));
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetTextColor(hdc, COLORREF(0x00F7F5F5));
                let mut tr = RECT { left: pr.left + 8, top: pr.top + 4, right: pr.right - 8, bottom: pr.bottom - 4 };
                let _ = DrawTextW(hdc, &mut wide.clone()[..wide.len() - 1], &mut tr, DT_SINGLELINE | DT_VCENTER | DT_LEFT);
                let _ = SelectObject(hdc, old_f);
            }
        }
    }
}

pub struct RecPicker {
    pub hwnd: HWND,
    state: *mut PickerState,
}

impl RecPicker {
    pub fn show(notify_hwnd: HWND, virtual_rect: Rect, source: SourceType, exclude: Vec<isize>) -> Result<Self> {
        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotRecPicker");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(picker_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_CROSS).unwrap_or_default() },
            lpszClassName: class,
            ..Default::default()
        };
        unsafe { let _ = RegisterClassExW(&wc); }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                class,
                w!("FastShot Record Picker"),
                WS_POPUP,
                virtual_rect.x,
                virtual_rect.y,
                virtual_rect.width as i32,
                virtual_rect.height as i32,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .context("CreateWindowExW rec picker failed")?
        };

        let label_font = unsafe {
            CreateFontW(
                -13, 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0,
                DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY, DEFAULT_PITCH.0 as u32, w!("Segoe UI"),
            )
        };
        let mut ex = exclude;
        ex.push(hwnd.0 as isize);

        let mut cur = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
        }
        let local_cur = POINT {
            x: cur.x - virtual_rect.x,
            y: cur.y - virtual_rect.y,
        };
        let (init_hover, init_title) = if source == SourceType::Window {
            if let Some(w) = window_at_point(cur.x, cur.y, &ex) {
                (w.rect.intersection(virtual_rect), w.title)
            } else {
                (None, String::new())
            }
        } else {
            (None, String::new())
        };

        let state = Box::into_raw(Box::new(PickerState {
            hwnd,
            notify_hwnd,
            virtual_rect,
            source,
            dragging: false,
            start_pt: local_cur,
            cur_pt: local_cur,
            hover_rect: init_hover,
            hover_title: init_title,
            exclude_hwnds: ex,
            result: None,
            label_font,
        }));

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            // 30% dim (alpha ~ 76) with magenta-near-black color key for clear interior
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0x00010001), 90, LWA_COLORKEY | LWA_ALPHA);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(Self { hwnd, state })
    }

    pub fn take_result(&mut self) -> Option<Rect> {
        unsafe {
            if self.state.is_null() { None } else { (*self.state).result.take() }
        }
    }
}

impl Drop for RecPicker {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            if !self.state.is_null() {
                let st = Box::from_raw(self.state);
                let _ = DeleteObject(HGDIOBJ(st.label_font.0));
                self.state = std::ptr::null_mut();
            }
        }
    }
}

unsafe extern "system" fn picker_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PickerState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            st.paint(hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            st.cur_pt = POINT { x, y };
            if !st.dragging && st.source == SourceType::Window {
                let sx = st.virtual_rect.x + x;
                let sy = st.virtual_rect.y + y;
                if let Some(w) = window_at_point(sx, sy, &st.exclude_hwnds) {
                    st.hover_rect = w.rect.intersection(st.virtual_rect);
                    st.hover_title = w.title;
                } else {
                    st.hover_rect = None;
                    st.hover_title.clear();
                }
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            st.cur_pt = POINT { x, y };
            st.start_pt = st.cur_pt;
            if st.source == SourceType::Window {
                let sx = st.virtual_rect.x + x;
                let sy = st.virtual_rect.y + y;
                if let Some(w) = window_at_point(sx, sy, &st.exclude_hwnds) {
                    st.hover_rect = w.rect.intersection(st.virtual_rect);
                    st.hover_title = w.title;
                }
                if let Some(r) = st.selected_rect() {
                    fastshot_capture_core::logger::log_info(&format!(
                        "RecPicker selected window '{}' rect=({},{}) {}x{}",
                        st.hover_title, r.x, r.y, r.width, r.height
                    ));
                    st.result = Some(r);
                    let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_RECPICK_DONE, WPARAM(0), LPARAM(0));
                } else {
                    fastshot_capture_core::logger::log_error(&format!(
                        "RecPicker window click found no valid window at ({sx},{sy})"
                    ));
                }
            } else {
                st.dragging = true;
                let _ = SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if st.dragging {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                st.cur_pt = POINT { x, y };
                let sel = st.selected_rect();
                st.dragging = false;
                let _ = ReleaseCapture();
                if let Some(r) = sel {
                    st.result = Some(r);
                    let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_RECPICK_DONE, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP | WM_KEYDOWN if msg == WM_RBUTTONUP || wparam.0 as u16 == VK_ESCAPE.0 => {
            if st.dragging {
                st.dragging = false;
                let _ = ReleaseCapture();
            }
            let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_RECPICK_CANCEL, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Click-through 2px red border drawn just outside a recorded region, excluded from capture.
pub struct RecBorder(HWND);

impl RecBorder {
    pub fn show(rect: Rect) -> Result<Self> {
        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotRecBorder");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(border_proc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        unsafe { let _ = RegisterClassExW(&wc); }

        let pad = 3i32;
        let x = rect.x - pad;
        let y = rect.y - pad;
        let w = rect.width as i32 + pad * 2;
        let h = rect.height as i32 + pad * 2;

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                class,
                w!(""),
                WS_POPUP,
                x, y, w, h,
                None, None, Some(hinst.into()), None,
            )
            .context("CreateWindowExW rec border failed")?
        };
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0x00010001), 255, LWA_COLORKEY);
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        Ok(Self(hwnd))
    }
}

impl Drop for RecBorder {
    fn drop(&mut self) {
        unsafe { let _ = DestroyWindow(self.0); }
    }
}

unsafe extern "system" fn border_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_PAINT {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let key = CreateSolidBrush(COLORREF(0x00010001));
        FillRect(hdc, &rc, key);
        let _ = DeleteObject(HGDIOBJ(key.0));
        let pen = CreatePen(PS_SOLID, 2, COLORREF(0x005F5AFF)); // #FF5A5F BGR
        let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
        let old_b = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let _ = Rectangle(hdc, 1, 1, rc.right - 1, rc.bottom - 1);
        let _ = SelectObject(hdc, old_b);
        let _ = SelectObject(hdc, old_p);
        let _ = DeleteObject(HGDIOBJ(pen.0));
        let _ = EndPaint(hwnd, &ps);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

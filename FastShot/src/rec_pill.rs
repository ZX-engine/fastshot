//! Compact floating recording indicator pill: ● MM:SS | Pause/Resume | Stop (excluded from capture).
use crate::d2d::{color_hex, create_d2d_factory, create_dwrite_factory, create_hwnd_rt, create_text_format, dpi_scale_at, pt, to_wide_no_nul};
use anyhow::{Context, Result};
use fastshot_capture_core::Rect;
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    ID2D1Factory, ID2D1HwndRenderTarget, D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, InvalidateRect, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_APP_REC_STOP: u32 = WM_APP + 107;
pub const WM_APP_REC_PAUSE: u32 = WM_APP + 108;
const TIMER_TICK: usize = 1;

struct PillState {
    hwnd: HWND,
    notify_hwnd: HWND,
    start: Instant,
    paused: bool,
    paused_total: Duration,
    pause_started: Option<Instant>,
    scale: f32,
    pause_rect: D2D_RECT_F,
    stop_rect: D2D_RECT_F,
    d2d: ID2D1Factory,
    font: IDWriteTextFormat,
    rt: Option<ID2D1HwndRenderTarget>,
}

impl PillState {
    fn elapsed_secs(&self) -> u64 {
        let mut d = self.start.elapsed().saturating_sub(self.paused_total);
        if let Some(ps) = self.pause_started {
            d = d.saturating_sub(ps.elapsed());
        }
        d.as_secs()
    }

    fn paint(&mut self) {
        let mut wr = windows::Win32::Foundation::RECT::default();
        unsafe { let _ = GetClientRect(self.hwnd, &mut wr); }
        let cw = (wr.right - wr.left).max(1) as u32;
        let ch = (wr.bottom - wr.top).max(1) as u32;
        if self.rt.is_none() {
            self.rt = create_hwnd_rt(&self.d2d, self.hwnd, cw, ch).ok();
        }
        let Some(rt) = self.rt.clone() else { return; };
        let s = self.scale;
        let secs = self.elapsed_secs();
        let label = format!("{:02}:{:02}", secs / 60, secs % 60);
        unsafe {
            rt.BeginDraw();
            rt.Clear(Some(&color_hex(0x202024, 1.0)));
            if let (Ok(border), Ok(red), Ok(dim_bg), Ok(text), Ok(amber)) = (
                rt.CreateSolidColorBrush(&color_hex(0xFFFFFF, 0.12), None),
                rt.CreateSolidColorBrush(&color_hex(0xFF5A5F, 1.0), None),
                rt.CreateSolidColorBrush(&color_hex(0x2A2A2F, 1.0), None),
                rt.CreateSolidColorBrush(&color_hex(0xF5F5F7, 1.0), None),
                rt.CreateSolidColorBrush(&color_hex(0xFFB020, 1.0), None),
            ) {
                let outer = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: 0.5, top: 0.5, right: cw as f32 - 0.5, bottom: ch as f32 - 0.5 },
                    radiusX: (ch as f32) * 0.5,
                    radiusY: (ch as f32) * 0.5,
                };
                rt.DrawRoundedRectangle(&outer, &border, 1.0, None);
                let cy = ch as f32 * 0.5;
                let dot_b = if self.paused { &amber } else { &red };
                rt.FillEllipse(&D2D1_ELLIPSE { point: pt(15.0 * s, cy), radiusX: 4.5 * s, radiusY: 4.5 * s }, dot_b);
                let tr = D2D_RECT_F { left: 22.0 * s, top: 0.0, right: self.pause_rect.left - 4.0 * s, bottom: ch as f32 };
                let t = to_wide_no_nul(&label);
                rt.DrawText(&t, &self.font, &tr, &text, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);

                let pr = D2D1_ROUNDED_RECT { rect: self.pause_rect, radiusX: 6.0 * s, radiusY: 6.0 * s };
                rt.FillRoundedRectangle(&pr, &dim_bg);
                rt.DrawRoundedRectangle(&pr, &border, 1.0, None);
                let ptxt = to_wide_no_nul(if self.paused { "Resume" } else { "Pause" });
                rt.DrawText(&ptxt, &self.font, &self.pause_rect, &text, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);

                let sr = D2D1_ROUNDED_RECT { rect: self.stop_rect, radiusX: 6.0 * s, radiusY: 6.0 * s };
                rt.FillRoundedRectangle(&sr, &red);
                let stxt = to_wide_no_nul("Stop");
                rt.DrawText(&stxt, &self.font, &self.stop_rect, &text, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
            if rt.EndDraw(None, None).is_err() {
                self.rt = None;
            }
        }
    }
}

pub struct RecPill {
    pub hwnd: HWND,
    state: *mut PillState,
}

impl RecPill {
    pub fn show(notify_hwnd: HWND, monitor_rect: Rect) -> Result<Self> {
        let d2d = create_d2d_factory()?;
        let dwrite = create_dwrite_factory()?;
        let scale = dpi_scale_at(monitor_rect.x + 20, monitor_rect.y + 20);
        let font = create_text_format(&dwrite, 12.0 * scale, true)?;
        unsafe {
            let _ = font.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = font.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        }
        let w = (212.0 * scale).round() as i32;
        let h = (34.0 * scale).round() as i32;
        let stop_rect = D2D_RECT_F {
            left: w as f32 - 58.0 * scale,
            top: 5.0 * scale,
            right: w as f32 - 6.0 * scale,
            bottom: h as f32 - 5.0 * scale,
        };
        let pause_rect = D2D_RECT_F {
            left: stop_rect.left - 62.0 * scale,
            top: 5.0 * scale,
            right: stop_rect.left - 4.0 * scale,
            bottom: h as f32 - 5.0 * scale,
        };
        let hinst = unsafe { GetModuleHandleW(None)? };
        let class = w!("FastShotRecPill");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_HAND).unwrap_or_default() },
            lpszClassName: class,
            ..Default::default()
        };
        unsafe { let _ = RegisterClassExW(&wc); }
        let x = monitor_rect.x + ((monitor_rect.width as i32 - w) / 2);
        let y = monitor_rect.y + (10.0 * scale) as i32;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("FastShot Recording"),
                WS_POPUP,
                x, y, w, h,
                None, None, Some(hinst.into()), None,
            )
            .context("CreateWindowExW rec pill failed")?
        };
        let state = Box::into_raw(Box::new(PillState {
            hwnd,
            notify_hwnd,
            start: Instant::now(),
            paused: false,
            paused_total: Duration::ZERO,
            pause_started: None,
            scale,
            pause_rect,
            stop_rect,
            d2d,
            font,
            rt: None,
        }));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, h, h);
            if !rgn.is_invalid() { let _ = SetWindowRgn(hwnd, Some(rgn), true); }
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(Some(hwnd), TIMER_TICK, 500, None);
        }
        Ok(Self { hwnd, state })
    }

    pub fn set_paused(&mut self, paused: bool) {
        unsafe {
            if !self.state.is_null() {
                let st = &mut *self.state;
                if st.paused != paused {
                    st.paused = paused;
                    if paused {
                        st.pause_started = Some(Instant::now());
                    } else if let Some(ps) = st.pause_started.take() {
                        st.paused_total += ps.elapsed();
                    }
                    let _ = InvalidateRect(Some(self.hwnd), None, false);
                }
            }
        }
    }
}

impl Drop for RecPill {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_TICK);
            let _ = DestroyWindow(self.hwnd);
            if !self.state.is_null() {
                drop(Box::from_raw(self.state));
                self.state = std::ptr::null_mut();
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PillState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;
    match msg {
        WM_PAINT => {
            let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
            let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
            st.paint();
            let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER if wparam.0 == TIMER_TICK => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let sr = st.stop_rect;
            let pr = st.pause_rect;
            if x >= sr.left && x <= sr.right && y >= sr.top && y <= sr.bottom {
                let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_REC_STOP, WPARAM(0), LPARAM(0));
            } else if x >= pr.left && x <= pr.right && y >= pr.top && y <= pr.bottom {
                let _ = PostMessageW(Some(st.notify_hwnd), WM_APP_REC_PAUSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
